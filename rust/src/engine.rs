//! Motor de descarga de depots: pool fijo de workers con backpressure,
//! cancelacion cooperativa por token, resume por state file y progreso
//! por callback. Sin runtime async: threads acotados y buffers acotados,
//! para que el consumo no dependa del tamano del depot y el proceso
//! siempre termine (nada de daemons ni sesiones persistentes).

use crate::chunk;
use crate::manifest::{flags, hex, Manifest};
use crate::Error;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

/// Tope de bytes por chunk descargado (los chunks de Steam rondan 1 MiB
/// comprimidos; el tope corta respuestas absurdas sin afectar depots reales).
pub const MAX_CHUNK_BYTES: u64 = 32 * 1024 * 1024;
pub const DEFAULT_MAX_CONCURRENT: usize = 8;
pub const MAX_CONCURRENT_LIMIT: usize = 32;

#[derive(Clone, Default)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Relaxed);
    }
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }
}

#[derive(Clone, Debug)]
pub enum ProgressEvent {
    Started {
        total_bytes: u64,
        total_chunks: usize,
        skipped_chunks: usize,
    },
    ChunkCompleted {
        done_bytes: u64,
        total_bytes: u64,
        done_chunks: usize,
        total_chunks: usize,
    },
    FileCompleted {
        path: String,
    },
}

#[derive(Clone, Debug, Default)]
pub struct DownloadReport {
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub chunks_downloaded: usize,
    pub chunks_skipped: usize,
    pub files_completed: usize,
}

pub struct DownloadRequest {
    pub app_id: u32,
    pub manifest: Manifest,
    pub depot_key: Option<[u8; 32]>,
    pub output_dir: PathBuf,
    pub max_concurrent: usize,
    /// Base del CDN, p. ej. `https://cache1.example` o el fixture local
    /// `http://127.0.0.1:PORT`. La URL del chunk es
    /// `{cdn_base}/depot/{depot_id}/chunk/{sha_hex}`.
    pub cdn_base: String,
    /// Bases CDN alternativas en orden de preferencia (descubrimiento CM).
    /// Si no esta vacio manda sobre `cdn_base`; cada chunk rota de base
    /// entre reintentos.
    pub cdn_bases: Vec<String>,
    /// Token de autorizacion CDN (secreto, va como query; nunca loguear).
    pub cdn_auth_token: Option<String>,
    /// Re-verificar archivos existentes por SHA-1 y re-descargar los que
    /// no coincidan, ignorando el state de resume para esos archivos.
    pub validate: bool,
}

struct ChunkJob {
    sha: [u8; 20],
    crc: u32,
    cb_original: u32,
    cb_compressed: u32,
    /// Destinos (indice de archivo, offset) que comparten este chunk.
    targets: Vec<(usize, u64)>,
}

fn safe_join(base: &Path, rel: &str) -> Result<PathBuf, Error> {
    let rel = rel.replace('\\', "/");
    let mut out = base.to_path_buf();
    for part in Path::new(&rel).components() {
        match part {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            _ => return Err(Error::Config(format!("ruta insegura en manifest: {rel}"))),
        }
    }
    Ok(out)
}

fn state_path(output_dir: &Path, depot_id: u32, gid: u64) -> PathBuf {
    output_dir
        .join(".DepotDownloader")
        .join(format!("state-{depot_id}-{gid}.json"))
}

fn load_state(path: &Path) -> HashSet<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str::<Vec<String>>(&text)
            .map(|v| v.into_iter().collect())
            .unwrap_or_default(),
        Err(_) => HashSet::new(),
    }
}

fn save_state(path: &Path, done: &HashSet<String>) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut ids: Vec<&String> = done.iter().collect();
    ids.sort();
    let tmp = path.with_extension("json.tmp");
    if let Ok(text) = serde_json::to_string(&ids) {
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

fn file_sha1(path: &Path) -> Option<[u8; 20]> {
    use sha1::{Digest, Sha1};
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha1::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(hasher.finalize().into())
}

fn fetch_chunk(
    agent: &ureq::Agent,
    urls: &[String],
    max_bytes: u64,
    cancel: &CancelToken,
) -> Result<Vec<u8>, Error> {
    // La URL puede llevar auth token: los errores nunca la incluyen.
    let mut last_err = String::new();
    for attempt in 0..3u32 {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(200 * (attempt as u64)));
        }
        let url = &urls[(attempt as usize) % urls.len()];
        match agent.get(url).call() {
            Ok(mut resp) => {
                let read = resp
                    .body_mut()
                    .with_config()
                    .limit(max_bytes + 1)
                    .read_to_vec();
                match read {
                    Ok(bytes) => {
                        if bytes.len() as u64 > max_bytes {
                            return Err(Error::Chunk(format!(
                                "chunk supera el tope de {max_bytes} bytes"
                            )));
                        }
                        return Ok(bytes);
                    }
                    Err(_) => last_err = "lectura de chunk interrumpida".into(),
                }
            }
            Err(ureq::Error::StatusCode(code)) => last_err = format!("GET chunk HTTP {code}"),
            Err(_) => last_err = "GET chunk: error de transporte".into(),
        }
    }
    Err(Error::Network(last_err))
}

/// Ejecuta la descarga completa. Bloqueante; la cancelacion es cooperativa
/// (se chequea entre chunks, entre reintentos y antes de cada GET) y el
/// state de resume queda persistido tras cada chunk verificado, asi que
/// cancelar y reanudar nunca re-descarga chunks ya buenos.
pub fn download(
    request: &DownloadRequest,
    cancel: &CancelToken,
    progress: &(dyn Fn(ProgressEvent) + Send + Sync),
) -> Result<DownloadReport, Error> {
    let max_concurrent = request.max_concurrent.clamp(1, MAX_CONCURRENT_LIMIT);
    let manifest = &request.manifest;
    let depot_id = manifest.depot_id;
    std::fs::create_dir_all(&request.output_dir)
        .map_err(|e| Error::Io(format!("crear {}: {e}", request.output_dir.display())))?;

    // Preparar archivos destino (directorios, symlinks, tamanos).
    let mut handles: Vec<Option<Arc<std::fs::File>>> = Vec::with_capacity(manifest.files.len());
    let mut file_paths: Vec<PathBuf> = Vec::with_capacity(manifest.files.len());
    for file in &manifest.files {
        let path = safe_join(&request.output_dir, &file.filename)?;
        file_paths.push(path.clone());
        if file.flags & flags::DIRECTORY != 0 {
            std::fs::create_dir_all(&path)
                .map_err(|e| Error::Io(format!("mkdir {}: {e}", path.display())))?;
            handles.push(None);
            continue;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| Error::Io(format!("mkdir {}: {e}", parent.display())))?;
        }
        if file.flags & flags::SYMLINK != 0 {
            #[cfg(unix)]
            {
                let _ = std::fs::remove_file(&path);
                if let Some(target) = &file.linktarget {
                    let _ = std::os::unix::fs::symlink(target, &path);
                }
            }
            handles.push(None);
            continue;
        }
        let handle = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .open(&path)
            .map_err(|e| Error::Io(format!("abrir {}: {e}", path.display())))?;
        handle
            .set_len(file.size)
            .map_err(|e| Error::Io(format!("set_len {}: {e}", path.display())))?;
        handles.push(Some(Arc::new(handle)));
    }
    let handles = Arc::new(handles);

    // Agrupar chunks unicos por sha (dedup entre archivos).
    let mut jobs_map: HashMap<[u8; 20], ChunkJob> = HashMap::new();
    for (idx, file) in manifest.files.iter().enumerate() {
        for c in &file.chunks {
            let job = jobs_map.entry(c.sha).or_insert_with(|| ChunkJob {
                sha: c.sha,
                crc: c.crc,
                cb_original: c.cb_original,
                cb_compressed: c.cb_compressed,
                targets: Vec::new(),
            });
            job.targets.push((idx, c.offset));
        }
    }
    let total_chunks = jobs_map.len();
    let total_bytes: u64 = jobs_map.values().map(|j| j.cb_original as u64).sum();

    // Resume: chunks ya verificados en corridas anteriores. Con validate,
    // un archivo cuyo SHA-1 no coincide invalida sus chunks del state.
    let state_file = state_path(&request.output_dir, depot_id, manifest.gid);
    let mut done_state = load_state(&state_file);
    if request.validate {
        for (idx, file) in manifest.files.iter().enumerate() {
            if let Some(expected) = file.sha_content {
                if file_sha1(&file_paths[idx]) != Some(expected) {
                    for c in &file.chunks {
                        done_state.remove(&hex(&c.sha));
                    }
                }
            }
        }
    }
    let done_state = Arc::new(Mutex::new(done_state));
    let todo: Vec<ChunkJob> = jobs_map
        .into_values()
        .filter(|j| !done_state.lock().unwrap().contains(&hex(&j.sha)))
        .collect();
    let skipped = total_chunks - todo.len();
    let done_bytes = Arc::new(AtomicU64::new(
        total_bytes - todo.iter().map(|j| j.cb_original as u64).sum::<u64>(),
    ));
    let done_chunks = Arc::new(AtomicU64::new(skipped as u64));
    progress(ProgressEvent::Started {
        total_bytes,
        total_chunks,
        skipped_chunks: skipped,
    });

    // Cola acotada: el productor bloquea si los workers van atras
    // (backpressure), la memoria de la cola es O(max_concurrent).
    let (tx, rx) = mpsc::sync_channel::<ChunkJob>(max_concurrent * 2);
    let rx = Arc::new(Mutex::new(rx));
    let failure: Arc<Mutex<Option<Error>>> = Arc::new(Mutex::new(None));
    let downloaded = Arc::new(AtomicU64::new(0));

    // Provider TLS ring (sin aws-lc/CMake: cross-compile a arm64/Windows
    // sin toolchain C pesada). Idempotente: si ya hay uno, se respeta.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cdn_bases: Vec<String> = if request.cdn_bases.is_empty() {
        vec![request.cdn_base.trim_end_matches('/').to_string()]
    } else {
        request
            .cdn_bases
            .iter()
            .map(|b| b.trim_end_matches('/').to_string())
            .collect()
    };
    // Un CDN loopback (fixture/LanCache local) va directo, nunca por el
    // proxy del entorno; para hosts remotos se respeta el proxy del SO.
    let loopback = cdn_bases.iter().all(|b| {
        b.contains("://127.0.0.1") || b.contains("://localhost") || b.contains("://[::1]")
    });
    let mut config = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(120)))
        .timeout_connect(Some(Duration::from_secs(15)));
    if loopback {
        config = config.proxy(None);
    }
    let agent = config.build().new_agent();

    std::thread::scope(|scope| {
        // Productor.
        let cancel_prod = cancel.clone();
        let failure_prod = failure.clone();
        let producer = scope.spawn(move || {
            // try_send con espera corta: si los workers salen por
            // cancelacion/fallo, el productor no queda bloqueado en una
            // cola llena (eso colgaba el join y dejaba el proceso vivo).
            'outer: for mut job in todo {
                loop {
                    if cancel_prod.is_cancelled() || failure_prod.lock().unwrap().is_some() {
                        break 'outer;
                    }
                    match tx.try_send(job) {
                        Ok(()) => break,
                        Err(mpsc::TrySendError::Full(returned)) => {
                            job = returned;
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(mpsc::TrySendError::Disconnected(_)) => break 'outer,
                    }
                }
            }
        });

        let mut workers = Vec::new();
        for _ in 0..max_concurrent {
            let rx = rx.clone();
            let failure = failure.clone();
            let done_state = done_state.clone();
            let done_bytes = done_bytes.clone();
            let done_chunks = done_chunks.clone();
            let downloaded = downloaded.clone();
            let handles = handles.clone();
            let agent = agent.clone();
            let cdn_bases = cdn_bases.clone();
            let cdn_auth_token = request.cdn_auth_token.clone();
            let state_file = state_file.clone();
            let depot_key = request.depot_key;
            let cancel = cancel.clone();
            workers.push(scope.spawn(move || loop {
                if cancel.is_cancelled() || failure.lock().unwrap().is_some() {
                    return;
                }
                let job = {
                    let guard = rx.lock().unwrap();
                    guard.recv()
                };
                let Ok(job) = job else { return };
                let sha_hex = hex(&job.sha);
                let urls: Vec<String> = cdn_bases
                    .iter()
                    .map(|base| {
                        let mut url = format!("{base}/depot/{depot_id}/chunk/{sha_hex}");
                        if let Some(token) = &cdn_auth_token {
                            url.push('?');
                            url.push_str(token);
                        }
                        url
                    })
                    .collect();
                let max_bytes = (job.cb_compressed as u64)
                    .saturating_mul(2)
                    .clamp(64 * 1024, MAX_CHUNK_BYTES);
                let result = fetch_chunk(&agent, &urls, max_bytes, &cancel).and_then(|bytes| {
                    chunk::process_chunk(
                        &bytes,
                        depot_key.as_ref(),
                        job.cb_original as usize,
                        job.crc,
                    )
                });
                let plain = match result {
                    Ok(p) => p,
                    Err(Error::Cancelled) => return,
                    Err(e) => {
                        *failure.lock().unwrap() = Some(e);
                        return;
                    }
                };
                for (file_idx, offset) in &job.targets {
                    if let Some(handle) = &handles[*file_idx] {
                        if let Err(e) = write_at(handle, &plain, *offset) {
                            *failure.lock().unwrap() =
                                Some(Error::Io(format!("escribir chunk {sha_hex}: {e}")));
                            return;
                        }
                    }
                }
                {
                    let mut state = done_state.lock().unwrap();
                    state.insert(sha_hex);
                    save_state(&state_file, &state);
                }
                downloaded.fetch_add(1, Ordering::Relaxed);
                let db = done_bytes.fetch_add(job.cb_original as u64, Ordering::Relaxed)
                    + job.cb_original as u64;
                let dc = done_chunks.fetch_add(1, Ordering::Relaxed) + 1;
                progress(ProgressEvent::ChunkCompleted {
                    done_bytes: db,
                    total_bytes,
                    done_chunks: dc as usize,
                    total_chunks,
                });
            }));
        }
        let _ = producer.join();
        for w in workers {
            let _ = w.join();
        }
    });

    if let Some(err) = failure.lock().unwrap().take() {
        return Err(err);
    }
    if cancel.is_cancelled() && (done_chunks.load(Ordering::Relaxed) as usize) < total_chunks {
        return Err(Error::Cancelled);
    }

    // Permisos ejecutables y verificacion final opcional.
    let mut files_completed = 0usize;
    for (idx, file) in manifest.files.iter().enumerate() {
        if file.flags & flags::DIRECTORY != 0 || file.flags & flags::SYMLINK != 0 {
            continue;
        }
        #[cfg(unix)]
        if file.flags & flags::EXECUTABLE != 0 {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                std::fs::set_permissions(&file_paths[idx], std::fs::Permissions::from_mode(0o755));
        }
        if request.validate {
            if let Some(expected) = file.sha_content {
                if file_sha1(&file_paths[idx]) != Some(expected) {
                    return Err(Error::Chunk(format!(
                        "verificacion SHA-1 fallo para {}",
                        file.filename
                    )));
                }
            }
        }
        files_completed += 1;
        progress(ProgressEvent::FileCompleted {
            path: file.filename.clone(),
        });
    }

    Ok(DownloadReport {
        downloaded_bytes: done_bytes.load(Ordering::Relaxed),
        total_bytes,
        chunks_downloaded: downloaded.load(Ordering::Relaxed) as usize,
        chunks_skipped: skipped,
        files_completed,
    })
}

#[cfg(unix)]
fn write_at(file: &std::fs::File, data: &[u8], offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(data, offset)
}

#[cfg(not(unix))]
fn write_at(file: &std::fs::File, data: &[u8], offset: u64) -> std::io::Result<()> {
    use std::io::{Seek, SeekFrom};
    // En Windows no hay pwrite en std: seek+write serializado por un lock
    // global de escritura (correcto; el paralelismo de red se mantiene).
    static WRITE_LOCK: Mutex<()> = Mutex::new(());
    let _guard = WRITE_LOCK.lock().unwrap();
    let mut handle = file;
    handle.seek(SeekFrom::Start(offset))?;
    handle.write_all(data)
}
