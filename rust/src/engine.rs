//! Motor de descarga de depots: pool fijo de workers con backpressure,
//! cancelacion cooperativa por token, resume por state file y progreso
//! por callback. Sin runtime async: threads acotados y buffers acotados,
//! para que el consumo no dependa del tamano del depot y el proceso
//! siempre termine (nada de daemons ni sesiones persistentes).

use crate::chunk;
use crate::delta::{diff_manifests, normalize_filename, record_installed, ManifestDiff};
use crate::manifest::{flags, hex, Manifest};
use crate::Error;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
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
    /// Fase delta: un chunk reusado quedó verificado en staging o copiado
    /// a destino. Cancelar desde el callback corta entre chunks.
    DeltaReuse {
        reused_chunks: usize,
        total_reusable: usize,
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
    /// Delta: chunks reusados verificados en disco (no del state).
    pub chunks_reused_delta: usize,
    /// Bytes de chunk que el reuso evitó descargar.
    pub bytes_saved: u64,
    pub files_unchanged: usize,
    pub files_added: usize,
    pub files_changed: usize,
    /// Entradas obsoletas del manifest anterior borradas tras el éxito.
    pub files_removed: usize,
    /// Borrados que fallaron (permisos/en uso): aviso, no fracaso total.
    pub removal_errors: Vec<String>,
    pub delta_used: bool,
    pub previous_gid: Option<u64>,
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
    /// Manifest instalado anterior (delta). El caller lo resuelve del
    /// registro `installed-{depot}.json` o de `-previous-manifest`; el
    /// motor no decide política de rutas. `None` = verificar en destino
    /// sin borrado de obsoletos.
    pub previous: Option<Manifest>,
    /// Branch instalada (para el registro). Default `public`.
    pub branch: String,
    /// Reuso delta + verificación en disco. `false` = descarga completa
    /// (el registro igual se actualiza al éxito).
    pub delta: bool,
    /// Borrar obsoletos del manifest anterior tras el éxito.
    pub delete_obsolete: bool,
    /// Escribir manifest instalado + puntero tras el éxito.
    pub record_installed: bool,
}

impl Default for DownloadRequest {
    fn default() -> Self {
        Self {
            app_id: 0,
            manifest: Manifest::default(),
            depot_key: None,
            output_dir: PathBuf::new(),
            max_concurrent: DEFAULT_MAX_CONCURRENT,
            cdn_base: String::new(),
            cdn_bases: Vec::new(),
            cdn_auth_token: None,
            validate: false,
            previous: None,
            branch: "public".to_string(),
            delta: true,
            delete_obsolete: true,
            record_installed: true,
        }
    }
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

fn sha1_of(data: &[u8]) -> [u8; 20] {
    use sha1::{Digest, Sha1};
    Sha1::digest(data).into()
}

/// Lee un rango de un archivo regular (nunca sigue symlinks: un symlink
/// en destino es un tipo viejo a reemplazar, no una fuente de reuso).
fn read_range(path: &Path, offset: u64, len: usize) -> Option<Vec<u8>> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() < offset + len as u64 {
        return None;
    }
    let mut file = std::fs::File::open(path).ok()?;
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

/// Bytes del rango si su SHA-1 coincide con el sha del chunk.
fn verified_range(path: &Path, offset: u64, len: usize, sha: &[u8; 20]) -> Option<Vec<u8>> {
    let bytes = read_range(path, offset, len)?;
    if sha1_of(&bytes) == *sha {
        Some(bytes)
    } else {
        None
    }
}

fn staging_path(output_dir: &Path, sha: &[u8; 20]) -> PathBuf {
    output_dir
        .join(".DepotDownloader")
        .join("staging")
        .join(format!("chunk-{}.bin", hex(sha)))
}

/// Target de symlink válido: relativo, acotado, sin escapar del destino
/// al normalizar contra la carpeta que lo contiene.
fn valid_link_target(output_dir: &Path, link_path: &Path, target: &str) -> bool {
    if target.is_empty() || target.len() > 4096 {
        return false;
    }
    let target_path = Path::new(target);
    if target_path.is_absolute() {
        return false;
    }
    // Profundidad del link dentro del destino: los `..` no pueden pasarla.
    let rel = match link_path.strip_prefix(output_dir) {
        Ok(r) => r,
        Err(_) => return false,
    };
    let mut depth = rel.components().count().saturating_sub(1) as i64;
    for part in target_path.components() {
        match part {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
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

    // Rutas destino sin tocar disco todavía: la verificación delta lee
    // los archivos viejos en su tamaño anterior, antes de truncar nada.
    let mut file_paths: Vec<PathBuf> = Vec::with_capacity(manifest.files.len());
    for file in &manifest.files {
        file_paths.push(safe_join(&request.output_dir, &file.filename)?);
    }

    // Manifest anterior válido solo si es del mismo depot y con nombres
    // en claro; si no, se ignora (sin reuso cruzado ni borrado) y queda
    // la verificación en destino.
    let previous: Option<&Manifest> = if request.delta {
        request
            .previous
            .as_ref()
            .filter(|prev| prev.depot_id == depot_id && !prev.filenames_encrypted)
    } else {
        None
    };
    let diff: Option<ManifestDiff> = match previous {
        Some(prev) => Some(diff_manifests(prev, manifest)?),
        None => None,
    };
    let previous_gid = previous.map(|prev| prev.gid);
    let old_paths: Vec<Option<PathBuf>> = match previous {
        Some(prev) => prev
            .files
            .iter()
            .map(|f| safe_join(&request.output_dir, &f.filename).ok())
            .collect(),
        None => Vec::new(),
    };
    let old_keys: HashSet<String> = match previous {
        Some(prev) => prev
            .files
            .iter()
            .map(|f| normalize_filename(&f.filename).to_lowercase())
            .collect(),
        None => HashSet::new(),
    };

    // Agrupar chunks únicos por sha (dedup entre archivos). Directorios
    // y symlinks con linktarget no descargan chunks; un symlink sin
    // linktarget (v4) lleva el target como chunk y se baja como archivo.
    let mut jobs_map: HashMap<[u8; 20], ChunkJob> = HashMap::new();
    for (idx, file) in manifest.files.iter().enumerate() {
        if file.flags & flags::DIRECTORY != 0 {
            continue;
        }
        if file.flags & flags::SYMLINK != 0 && file.linktarget.is_some() {
            continue;
        }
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
    // un archivo cuyo SHA-1 no coincide invalida sus chunks del state
    // (antes de truncar: el tamaño viejo todavía permite verificar).
    let state_file = state_path(&request.output_dir, depot_id, manifest.gid);
    let mut done_state = load_state(&state_file);
    if request.validate {
        for (idx, file) in manifest.files.iter().enumerate() {
            if file.flags & (flags::DIRECTORY | flags::SYMLINK) != 0 {
                continue;
            }
            if let Some(expected) = file.sha_content {
                if file_sha1(&file_paths[idx]) != Some(expected) {
                    for c in &file.chunks {
                        done_state.remove(&hex(&c.sha));
                    }
                }
            }
        }
    }

    // Verificación de reuso delta: cada chunk candidato se verifica por
    // SHA-1 del rango en disco (destino al mismo offset, fuente del
    // manifest anterior en cualquier archivo/offset, o staging de una
    // copia cancelada). Lo verificado en todos sus destinos siembra el
    // state; lo que hay que mover pasa por staging por chunk, así
    // cancelar y reanudar no rehace copias ni pisa fuentes.
    let mut chunks_reused_delta = 0usize;
    let mut bytes_saved = 0u64;
    let mut copy_plan: HashMap<[u8; 20], Vec<(usize, u64)>> = HashMap::new();
    if request.delta {
        let mut candidates: Vec<&ChunkJob> = jobs_map
            .values()
            .filter(|j| request.validate || !done_state.contains(&hex(&j.sha)))
            .collect();
        candidates.sort_by_key(|j| j.sha);
        let total_reusable = diff
            .as_ref()
            .map(|d| d.chunks_reusable)
            .unwrap_or(candidates.len());
        for job in candidates {
            if cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            if job.cb_original as u64 > MAX_CHUNK_BYTES {
                continue;
            }
            let len = job.cb_original as usize;
            let was_in_state = done_state.contains(&hex(&job.sha));
            let mut in_place: Vec<(usize, u64)> = Vec::new();
            let mut source_bytes: Option<Vec<u8>> = None;
            for &(file_idx, offset) in &job.targets {
                if let Some(bytes) = verified_range(&file_paths[file_idx], offset, len, &job.sha) {
                    in_place.push((file_idx, offset));
                    if source_bytes.is_none() {
                        source_bytes = Some(bytes);
                    }
                }
            }
            if in_place.len() == job.targets.len() {
                if !was_in_state {
                    done_state.insert(hex(&job.sha));
                    chunks_reused_delta += 1;
                    bytes_saved += job.cb_original as u64;
                    progress(ProgressEvent::DeltaReuse {
                        reused_chunks: chunks_reused_delta,
                        total_reusable,
                    });
                }
                continue;
            }
            // Fuente para copiar: staging previo, destino parcial o
            // cualquier ubicación del manifest anterior.
            let staged = staging_path(&request.output_dir, &job.sha);
            if source_bytes.is_none() {
                source_bytes = verified_range(&staged, 0, len, &job.sha);
            }
            if source_bytes.is_none() {
                if let Some(d) = &diff {
                    if let Some(sources) = d.reuse_sources.get(&job.sha) {
                        for source in sources {
                            if source.cb_original != job.cb_original {
                                continue;
                            }
                            if let Some(Some(old_path)) = old_paths.get(source.file_idx) {
                                if let Some(bytes) =
                                    verified_range(old_path, source.offset, len, &job.sha)
                                {
                                    source_bytes = Some(bytes);
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            match source_bytes {
                Some(bytes) => {
                    // A staging atómico antes de preparar/truncar destinos.
                    if verified_range(&staged, 0, len, &job.sha).is_none() {
                        if let Some(parent) = staged.parent() {
                            std::fs::create_dir_all(parent)
                                .map_err(|e| Error::Io(format!("crear staging: {e}")))?;
                        }
                        let tmp = staged.with_extension("bin.tmp");
                        std::fs::write(&tmp, &bytes)
                            .map_err(|e| Error::Io(format!("escribir staging: {e}")))?;
                        std::fs::rename(&tmp, &staged)
                            .map_err(|e| Error::Io(format!("renombrar staging: {e}")))?;
                    }
                    let needing: Vec<(usize, u64)> = job
                        .targets
                        .iter()
                        .copied()
                        .filter(|t| !in_place.contains(t))
                        .collect();
                    copy_plan.insert(job.sha, needing);
                    if !was_in_state {
                        chunks_reused_delta += 1;
                        bytes_saved += job.cb_original as u64;
                    }
                    progress(ProgressEvent::DeltaReuse {
                        reused_chunks: chunks_reused_delta,
                        total_reusable,
                    });
                }
                None => {
                    // Validate re-verificó y no está: fuera del state.
                    if was_in_state {
                        done_state.remove(&hex(&job.sha));
                    }
                }
            }
        }
        save_state(&state_file, &done_state);
    }

    // Archivos sin cambios y ya completos: no se abren ni se les toca
    // el mtime. Completo = todos sus chunks en state/reuso en destino.
    let unchanged_set: HashSet<usize> = diff
        .as_ref()
        .map(|d| d.unchanged.iter().copied().collect())
        .unwrap_or_default();
    let mut unchanged_verified: HashSet<usize> = HashSet::new();
    for &idx in &unchanged_set {
        let file = &manifest.files[idx];
        let path = &file_paths[idx];
        let complete = if file.flags & flags::DIRECTORY != 0 {
            path.is_dir()
        } else if file.flags & flags::SYMLINK != 0 {
            match (&file.linktarget, std::fs::read_link(path)) {
                (Some(want), Ok(got)) => got == Path::new(want),
                _ => false,
            }
        } else {
            std::fs::symlink_metadata(path)
                .map(|m| m.file_type().is_file() && m.len() == file.size)
                .unwrap_or(false)
                && file
                    .chunks
                    .iter()
                    .all(|c| done_state.contains(&hex(&c.sha)))
        };
        if complete {
            unchanged_verified.insert(idx);
        }
    }

    // Preparar archivos destino (directorios, tamaños, cambios de tipo).
    // Los symlinks se crean al final, tras borrar obsoletos: así un
    // directorio viejo donde va un symlink ya quedó vacío.
    let mut handles: Vec<Option<Arc<std::fs::File>>> = Vec::with_capacity(manifest.files.len());
    for (idx, file) in manifest.files.iter().enumerate() {
        let path = &file_paths[idx];
        let was_in_previous = old_keys.contains(&normalize_filename(&file.filename).to_lowercase());
        if unchanged_verified.contains(&idx) {
            handles.push(None);
            continue;
        }
        if file.flags & flags::DIRECTORY != 0 {
            if let Ok(meta) = std::fs::symlink_metadata(path) {
                if !meta.file_type().is_dir() {
                    if was_in_previous {
                        std::fs::remove_file(path).map_err(|e| {
                            Error::Io(format!("quitar archivo viejo {}: {e}", path.display()))
                        })?;
                    } else {
                        return Err(Error::Config(format!(
                            "{} existe como archivo y el manifest pide directorio; no estaba en el manifest anterior, no se borra",
                            file.filename
                        )));
                    }
                }
            }
            std::fs::create_dir_all(path)
                .map_err(|e| Error::Io(format!("mkdir {}: {e}", path.display())))?;
            handles.push(None);
            continue;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| Error::Io(format!("mkdir {}: {e}", parent.display())))?;
        }
        if file.flags & flags::SYMLINK != 0 && file.linktarget.is_some() {
            handles.push(None);
            continue;
        }
        // Archivo regular (o symlink v4 sin linktarget, que se baja como
        // archivo y se convierte al final).
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if meta.file_type().is_dir() {
                if was_in_previous {
                    std::fs::remove_dir_all(path).map_err(|e| {
                        Error::Io(format!("quitar directorio viejo {}: {e}", path.display()))
                    })?;
                } else {
                    return Err(Error::Config(format!(
                        "{} existe como directorio y el manifest pide archivo; no estaba en el manifest anterior, no se borra",
                        file.filename
                    )));
                }
            } else if meta.file_type().is_symlink() {
                // Nunca seguir un symlink al escribir chunks.
                std::fs::remove_file(path)
                    .map_err(|e| Error::Io(format!("quitar symlink {}: {e}", path.display())))?;
            }
        }
        let handle = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .open(path)
            .map_err(|e| Error::Io(format!("abrir {}: {e}", path.display())))?;
        handle
            .set_len(file.size)
            .map_err(|e| Error::Io(format!("set_len {}: {e}", path.display())))?;
        handles.push(Some(Arc::new(handle)));
    }
    let handles = Arc::new(handles);

    // Fase de copia desde staging (cancelable entre chunks; cada copia
    // marca el state, así reanudar no la rehace).
    if !copy_plan.is_empty() {
        let total_reusable = chunks_reused_delta;
        let mut shas: Vec<[u8; 20]> = copy_plan.keys().copied().collect();
        shas.sort();
        let mut copied = 0usize;
        for sha in shas {
            if cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let job = &jobs_map[&sha];
            let staged = staging_path(&request.output_dir, &sha);
            let Some(bytes) = verified_range(&staged, 0, job.cb_original as usize, &sha) else {
                // Staging corrupto: se descarta y el chunk se descarga.
                let _ = std::fs::remove_file(&staged);
                continue;
            };
            for &(file_idx, offset) in &copy_plan[&sha] {
                if let Some(handle) = &handles[file_idx] {
                    write_at(handle, &bytes, offset).map_err(|e| {
                        Error::Io(format!("copiar chunk reusado {}: {e}", hex(&sha)))
                    })?;
                }
            }
            done_state.insert(hex(&sha));
            save_state(&state_file, &done_state);
            let _ = std::fs::remove_file(&staged);
            copied += 1;
            progress(ProgressEvent::DeltaReuse {
                reused_chunks: copied,
                total_reusable,
            });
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

    // Verificación final opcional, antes de borrar obsoletos: si falla,
    // la instalación vieja y el puntero quedan como estaban.
    let mut files_completed = 0usize;
    for (idx, file) in manifest.files.iter().enumerate() {
        if file.flags & flags::DIRECTORY != 0 {
            continue;
        }
        if file.flags & flags::SYMLINK != 0 && file.linktarget.is_some() {
            continue;
        }
        #[cfg(unix)]
        if file.flags & flags::EXECUTABLE != 0 && file.flags & flags::SYMLINK == 0 {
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
        if file.flags & flags::SYMLINK == 0 {
            files_completed += 1;
        }
        progress(ProgressEvent::FileCompleted {
            path: file.filename.clone(),
        });
    }

    // Borrado de obsoletos: solo entradas del manifest anterior que ya
    // no están, tras descarga exitosa. Nunca nada ajeno al manifest
    // anterior; directorios se podan solo si quedaron vacíos.
    let mut files_removed = 0usize;
    let mut removal_errors: Vec<String> = Vec::new();
    if request.delete_obsolete {
        if let (Some(prev), Some(d)) = (previous, &diff) {
            let new_keys: HashSet<String> = manifest
                .files
                .iter()
                .map(|f| normalize_filename(&f.filename).to_lowercase())
                .collect();
            let mut prune_candidates: Vec<PathBuf> = Vec::new();
            for &old_idx in &d.removed {
                let old_file = &prev.files[old_idx];
                let Some(Some(path)) = old_paths.get(old_idx) else {
                    continue;
                };
                if old_file.flags & flags::DIRECTORY != 0 {
                    prune_candidates.push(path.clone());
                    continue;
                }
                match std::fs::symlink_metadata(path) {
                    Ok(meta) if meta.file_type().is_dir() => {
                        prune_candidates.push(path.clone());
                    }
                    Ok(_) => match std::fs::remove_file(path) {
                        Ok(()) => files_removed += 1,
                        Err(e) => removal_errors
                            .push(format!("borrar obsoleto {}: {e}", old_file.filename)),
                    },
                    Err(_) => {}
                }
                // Padres implícitos del archivo borrado, para podar si
                // quedaron vacíos y no están en el manifest nuevo.
                let mut parent = path.parent().map(|p| p.to_path_buf());
                while let Some(dir) = parent {
                    if dir == request.output_dir || !dir.starts_with(&request.output_dir) {
                        break;
                    }
                    if let Ok(rel) = dir.strip_prefix(&request.output_dir) {
                        let rel_key = normalize_filename(&rel.to_string_lossy()).to_lowercase();
                        if !new_keys.contains(&rel_key) {
                            prune_candidates.push(dir.clone());
                        }
                    }
                    parent = dir.parent().map(|p| p.to_path_buf());
                }
            }
            prune_candidates.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
            prune_candidates.dedup();
            for dir in prune_candidates {
                // remove_dir solo borra si está vacío: un archivo del
                // usuario adentro lo salva, sin error.
                if std::fs::remove_dir(&dir).is_ok() {
                    files_removed += 1;
                }
            }
        }
    }

    // Symlinks al final (con linktarget, o v4 con el target como chunk
    // ya descargado a archivo). Target validado: relativo y sin escapar.
    for (idx, file) in manifest.files.iter().enumerate() {
        if file.flags & flags::SYMLINK == 0 || unchanged_verified.contains(&idx) {
            continue;
        }
        let path = &file_paths[idx];
        let target = match &file.linktarget {
            Some(t) => t.clone(),
            None => {
                // v4: el contenido descargado es el target.
                let raw = std::fs::read(path).map_err(|e| {
                    Error::Io(format!("leer target de symlink {}: {e}", file.filename))
                })?;
                let end = raw.iter().position(|b| *b == 0).unwrap_or(raw.len());
                String::from_utf8(raw[..end].to_vec()).map_err(|_| {
                    Error::Manifest(format!("target de symlink no UTF-8 en {}", file.filename))
                })?
            }
        };
        if !valid_link_target(&request.output_dir, path, &target) {
            return Err(Error::Config(format!(
                "target de symlink inseguro en {}",
                file.filename
            )));
        }
        #[cfg(unix)]
        {
            if let Ok(meta) = std::fs::symlink_metadata(path) {
                if meta.file_type().is_dir() {
                    // Directorio viejo ya vacío tras borrar obsoletos.
                    std::fs::remove_dir(path).map_err(|e| {
                        Error::Io(format!(
                            "quitar directorio donde va symlink {}: {e}",
                            file.filename
                        ))
                    })?;
                } else {
                    let _ = std::fs::remove_file(path);
                }
            }
            std::os::unix::fs::symlink(&target, path)
                .map_err(|e| Error::Io(format!("crear symlink {}: {e}", file.filename)))?;
        }
        #[cfg(not(unix))]
        {
            // Sin symlinks en esta plataforma: queda el archivo con el
            // target como contenido (v4) o se crea con el target (v5),
            // y se avisa en el reporte en vez de fingir el link.
            if file.linktarget.is_some() {
                let _ = std::fs::write(path, &target);
            }
            removal_errors.push(format!(
                "symlink {} no creado en esta plataforma; queda archivo con el target",
                file.filename
            ));
        }
    }

    // Registro del instalado, solo tras éxito completo.
    if request.record_installed && depot_id != 0 {
        record_installed(
            &request.output_dir,
            manifest,
            request.app_id,
            &request.branch,
        )?;
    }

    Ok(DownloadReport {
        downloaded_bytes: done_bytes.load(Ordering::Relaxed),
        total_bytes,
        chunks_downloaded: downloaded.load(Ordering::Relaxed) as usize,
        chunks_skipped: skipped,
        files_completed,
        chunks_reused_delta,
        bytes_saved,
        files_unchanged: diff.as_ref().map(|d| d.unchanged.len()).unwrap_or(0),
        files_added: diff.as_ref().map(|d| d.added.len()).unwrap_or(0),
        files_changed: diff.as_ref().map(|d| d.changed.len()).unwrap_or(0),
        files_removed,
        removal_errors,
        delta_used: previous.is_some(),
        previous_gid,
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
