//! Binario CLI compatible. Salidas: 0 ok, 1 error, 2 uso/config,
//! 3 cancelado, 4 camino no implementado todavia (nunca exito falso),
//! 5 fallo de autenticacion con cuenta (credenciales/Guard/rate limit).

use depotdownloader_mod::cli::{parse_args, validate_auth_mode, AuthMode, HELP};
use depotdownloader_mod::engine::{CancelToken, DownloadRequest, ProgressEvent};
use depotdownloader_mod::manifest::{parse_depotkeys, parse_hex_key, parse_manifest};
use depotdownloader_mod::Error;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

fn main() {
    std::process::exit(run());
}

/// Callback de challenge QR: con --json-progress emite el evento
/// qr_challenge (URL + ASCII) por stdout; en humano dibuja el QR en
/// stderr. La URL es secreto efimero: solo este canal de display.
#[cfg(feature = "cm")]
fn qr_challenge_callback(json: bool) -> std::sync::Arc<dyn Fn(&str) + Send + Sync> {
    std::sync::Arc::new(move |url: &str| {
        let ascii = depotdownloader_mod::cm::render_qr_terminal(url);
        if json {
            println!(
                "{}",
                serde_json::json!({"event":"qr_challenge","challenge_url":url,
                    "qr_ascii":ascii})
            );
            let _ = std::io::stdout().flush();
        } else {
            eprintln!("Escanea este QR con la app de Steam:");
            if let Some(ascii) = ascii {
                eprint!("{ascii}");
            }
            eprintln!("{url}");
        }
    })
}

fn run() -> i32 {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let args = match parse_args(&argv) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    if args.help {
        print!("{HELP}");
        return 0;
    }
    if args.version {
        println!("DepotDownloaderMod {} (Rust)", depotdownloader_mod::VERSION);
        return 0;
    }
    let auth_mode = match validate_auth_mode(&args) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    if let Some(mode) = auth_mode {
        return run_auth_mode(&args, mode);
    }
    let workshop = args.pubfile.is_some() || args.ugc.is_some();
    if workshop && args.manifest_file.is_some() {
        eprintln!("error: -manifestfile no se combina con -pubfile/-ugc (ver --help)");
        return 2;
    }
    // Sin -app solo vale Workshop: -pubfile lo saca del item
    // (consumer_appid) y -ugc de UGC details si Steam lo entrega.
    if args.app_id.is_none() && !workshop {
        eprintln!("error: falta -app <id> (ver --help)");
        return 2;
    }

    if args.qr && args.manifest_file.is_some() {
        eprintln!("error: -qr requiere sesion CM; no se combina con -manifestfile");
        return 2;
    }
    #[cfg(not(feature = "cm"))]
    if args.qr {
        eprintln!("error: -qr requiere la feature cm (default); este build es --no-default-features");
        return 4;
    }
    if args.username.is_some() && args.manifest_file.is_some() {
        eprintln!(
            "aviso: con -manifestfile no hay sesion CM; -username se ignora en esta corrida."
        );
    }
    if args.username.is_none() && !args.qr
        && (args.remember_password || args.no_mobile || args.login_id.is_some())
    {
        eprintln!("aviso: -remember-password/-no-mobile/-loginid sin -username se ignoran.");
    }

    // Cancelacion desde el arranque: tambien cubre la fase CM.
    let sidecar = depotdownloader_mod::auth::sidecar_mode();
    let cancel = setup_cancel(sidecar);

    // Sin -manifestfile: resolver por la costura CM unica (feature cm),
    // anonima o con cuenta segun -username, para depot y Workshop.
    #[cfg(feature = "cm")]
    let auth = depotdownloader_mod::cm::AuthOptions {
        username: args.username.clone(),
        remember_password: args.remember_password,
        no_mobile: args.no_mobile,
        login_id: args.login_id,
        sidecar,
        qr: args.qr,
        on_qr_challenge: args.qr.then(|| qr_challenge_callback(args.json_progress)),
    };
    #[allow(unused_mut)] // sin feature cm nadie los reasigna
    let mut cm_cdn_bases: Vec<String> = Vec::new();
    #[allow(unused_mut)] // sin feature cm nadie los reasigna
    let mut cm_auth_token: Option<String> = None;
    #[allow(unused_mut)] // sin feature cm nadie los reasigna
    let mut cm_depot_key: Option<[u8; 32]> = None;
    #[allow(unused_mut)] // sin feature cm nadie los reasigna
    let mut effective_app: u32 = args.app_id.unwrap_or(0);
    let manifest_from_cm = if workshop {
        #[cfg(feature = "cm")]
        {
            // Claves provistas: -depotkeys (por depot de workshop o por
            // appId, como las pasa BlueStar) y DDM_DEPOT_KEY. Nunca argv.
            let mut provided_keys: Vec<(u32, [u8; 32])> = Vec::new();
            if let Some(keys_file) = &args.depot_keys_file {
                match std::fs::read_to_string(keys_file)
                    .map_err(|e| Error::Io(format!("leer depotkeys {keys_file}: {e}")))
                    .and_then(|text| parse_depotkeys(&text))
                {
                    Ok(keys) => provided_keys = keys,
                    Err(e) => {
                        eprintln!("error: {e}");
                        return 1;
                    }
                }
            }
            let mut provided_key: Option<[u8; 32]> = None;
            if let Ok(hex_key) = std::env::var("DDM_DEPOT_KEY") {
                match parse_hex_key(&hex_key) {
                    Ok(k) => provided_key = Some(k),
                    Err(e) => {
                        eprintln!("error: DDM_DEPOT_KEY: {e}");
                        return 2;
                    }
                }
            }
            match depotdownloader_mod::cm::resolve_workshop(
                args.app_id,
                args.pubfile,
                args.ugc,
                args.depot_id,
                &provided_keys,
                provided_key,
                &auth,
                &cancel,
            ) {
                Ok(depotdownloader_mod::cm::WorkshopResolution::Legacy {
                    app_id,
                    item_id,
                    filename,
                    file_size,
                    file_url,
                }) => {
                    if args.manifest_only {
                        println!("{filename}\t{file_size} bytes (legacy, descarga directa)");
                        return 0;
                    }
                    let output_dir = PathBuf::from(
                        args.dir
                            .clone()
                            .unwrap_or_else(|| format!("workshop/{app_id}/{item_id}")),
                    );
                    if !args.json_progress {
                        println!(
                            "Workshop legacy: app {app_id} item {item_id} archivo {filename} ({file_size} bytes)"
                        );
                    }
                    return download_legacy_cli(
                        &file_url,
                        &filename,
                        &output_dir,
                        file_size,
                        &cancel,
                        args.json_progress,
                    );
                }
                Ok(depotdownloader_mod::cm::WorkshopResolution::Depot(resolved)) => {
                    if !args.json_progress {
                        match &resolved.account {
                            Some(account) => println!(
                                "CM autenticado ({account}) Workshop: app {} depot {} manifest {} ({} servidores CDN)",
                                resolved.app_id,
                                resolved.depot_id,
                                resolved.gid,
                                resolved.cdn_bases.len()
                            ),
                            None => println!(
                                "CM anonimo Workshop: app {} depot {} manifest {} ({} servidores CDN)",
                                resolved.app_id,
                                resolved.depot_id,
                                resolved.gid,
                                resolved.cdn_bases.len()
                            ),
                        }
                    }
                    effective_app = resolved.app_id;
                    cm_cdn_bases = resolved.cdn_bases;
                    cm_auth_token = resolved.cdn_auth_token;
                    cm_depot_key = resolved.depot_key;
                    Some(resolved.manifest)
                }
                Err(Error::Cancelled) => {
                    eprintln!("Cancelado durante la resolucion Workshop.");
                    return 3;
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    return exit_code(&e);
                }
            }
        }
        #[cfg(not(feature = "cm"))]
        {
            eprintln!(
                "error: no implementado en este build (sin feature cm): Workshop (-pubfile/-ugc) necesita la sesion CM."
            );
            return 4;
        }
    } else if args.manifest_file.is_none() {
        #[cfg(feature = "cm")]
        {
            let branch = args.branch.clone().unwrap_or_else(|| "public".into());
            // Password de branch: entorno, archivo o prompt sin eco en
            // la terminal de control (/dev/tty o CONIN$) si no es
            // sidecar. Nunca argv (-branchpassword/-betapassword se
            // rechazan al parsear).
            let branch_password =
                match depotdownloader_mod::cm::BranchPassword::from_env_or_file() {
                    Ok(p) => p,
                    Err(e) => {
                        eprintln!("error: {e}");
                        return exit_code(&e);
                    }
                };
            let allow_prompt = !sidecar && depotdownloader_mod::auth::tty_available();
            match depotdownloader_mod::cm::resolve(
                args.app_id.unwrap(),
                args.depot_id,
                &branch,
                args.manifest_id,
                &auth,
                branch_password,
                allow_prompt,
                &cancel,
            ) {
                Ok(resolved) => {
                    if !args.json_progress {
                        match &resolved.account {
                            Some(account) => println!(
                                "CM autenticado ({account}): app {} depot {} branch {} manifest {} ({} servidores CDN)",
                                resolved.app_id,
                                resolved.depot_id,
                                resolved.branch,
                                resolved.gid,
                                resolved.cdn_bases.len()
                            ),
                            None => println!(
                                "CM anonimo: app {} depot {} branch {} manifest {} ({} servidores CDN)",
                                resolved.app_id,
                                resolved.depot_id,
                                resolved.branch,
                                resolved.gid,
                                resolved.cdn_bases.len()
                            ),
                        }
                    }
                    cm_cdn_bases = resolved.cdn_bases;
                    cm_auth_token = resolved.cdn_auth_token;
                    cm_depot_key = resolved.depot_key;
                    Some(resolved.manifest)
                }
                Err(Error::Cancelled) => {
                    eprintln!("Cancelado durante la resolucion CM.");
                    return 3;
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    return exit_code(&e);
                }
            }
        }
        #[cfg(not(feature = "cm"))]
        {
            if args.username.is_some() {
                eprintln!(
                    "error: no implementado en este build (sin feature cm): login con \
                     cuenta -username. Recompila con la feature cm (default)."
                );
            } else {
                eprintln!(
                    "error: no implementado en este build (sin feature cm): descarga sin \
                     -manifestfile. Camino disponible: -manifestfile + -depotkeys + DDM_CDN_BASE."
                );
            }
            return 4;
        }
    } else {
        None
    };

    let manifest_path = args.manifest_file.clone().unwrap_or_default();
    let mut manifest = match manifest_from_cm {
        Some(m) => m,
        None => {
            let data = match std::fs::read(&manifest_path) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("error: leer manifest {manifest_path}: {e}");
                    return 1;
                }
            };
            // El CDN sirve el manifest en zip; un archivo local puede venir igual.
            let raw = match unwrap_manifest(&data) {
                Ok(r) => r,
                Err(_) => data,
            };
            match parse_manifest(&raw) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            }
        }
    };
    if manifest.depot_id == 0 {
        if let Some(depot_id) = args.depot_id {
            manifest.depot_id = depot_id;
        }
    }
    if let Some(want) = args.depot_id {
        if manifest.depot_id != 0 && manifest.depot_id != want {
            eprintln!(
                "error: el manifest es del depot {} y se pidio -depot {want}",
                manifest.depot_id
            );
            return 2;
        }
    }

    // Depot key: CM (anonimo o con cuenta), o archivo -depotkeys / entorno.
    // Nunca argv.
    let mut depot_key: Option<[u8; 32]> = cm_depot_key;
    if let Some(keys_file) = &args.depot_keys_file {
        match std::fs::read_to_string(keys_file)
            .map_err(|e| Error::Io(format!("leer depotkeys {keys_file}: {e}")))
            .and_then(|text| parse_depotkeys(&text))
        {
            Ok(keys) => {
                // Por depot efectivo o por appId (BlueStar indexa asi la
                // key de Workshop). Si no hay match se conserva la de CM.
                match depotdownloader_mod::workshop::pick_provided_key(
                    &keys,
                    manifest.depot_id,
                    effective_app,
                ) {
                    Some(k) => depot_key = Some(k),
                    None => {
                        if depot_key.is_none() {
                            eprintln!(
                                "aviso: {keys_file} no trae clave para el depot {} ni para la app {}",
                                manifest.depot_id, effective_app
                            );
                        }
                    }
                }
            }
            Err(e) => {
                eprintln!("error: {e}");
                return 1;
            }
        }
    }
    if depot_key.is_none() {
        if let Ok(hex_key) = std::env::var("DDM_DEPOT_KEY") {
            match parse_hex_key(&hex_key) {
                Ok(k) => depot_key = Some(k),
                Err(e) => {
                    eprintln!("error: DDM_DEPOT_KEY: {e}");
                    return 2;
                }
            }
        }
    }

    if manifest.filenames_encrypted {
        match depot_key {
            Some(key) => {
                for file in &mut manifest.files {
                    match depotdownloader_mod::chunk::decrypt_filename(&file.filename, &key) {
                        Ok(name) => file.filename = name,
                        Err(e) => {
                            eprintln!("error: descifrar filename: {e}");
                            return 1;
                        }
                    }
                    if let Some(target) = &file.linktarget {
                        match depotdownloader_mod::chunk::decrypt_filename(target, &key) {
                            Ok(name) => file.linktarget = Some(name),
                            Err(e) => {
                                eprintln!("error: descifrar linktarget: {e}");
                                return 1;
                            }
                        }
                    }
                }
                manifest.filenames_encrypted = false;
            }
            None => {
                eprintln!(
                    "error: el manifest trae filenames cifrados y no hay depot key \
                     (-depotkeys o DDM_DEPOT_KEY)"
                );
                return 2;
            }
        }
    }

    // Con --json-progress, stdout es solo JSON lines: el resumen
    // humano contaminaria el stream que consume el supervisor.
    if !args.json_progress {
        println!(
            "Depot {} manifest {}: {} archivos, {} chunks, {} bytes instalados, {} a descargar",
            manifest.depot_id,
            manifest.gid,
            manifest.files.len(),
            manifest.chunk_count(),
            manifest.installed_bytes(),
            manifest.download_bytes()
        );
    }
    if args.manifest_only {
        for file in &manifest.files {
            println!(
                "{}\t{}\t{} chunks",
                file.filename,
                file.size,
                file.chunks.len()
            );
        }
        return 0;
    }

    let (cdn_base, cdn_bases, cdn_auth_token) = match std::env::var("DDM_CDN_BASE") {
        Ok(v) if !v.trim().is_empty() => (v, Vec::new(), None),
        _ if args.use_lancache => (
            "http://lancache.steamcontent.com".to_string(),
            Vec::new(),
            None,
        ),
        _ if !cm_cdn_bases.is_empty() => (String::new(), cm_cdn_bases, cm_auth_token),
        _ => {
            eprintln!(
                "error: sin base de CDN: defini DDM_CDN_BASE (fixture/LanCache), \
                 usa -use-lancache, o descarga sin -manifestfile para resolver por CM."
            );
            return 4;
        }
    };
    let output_dir = PathBuf::from(
        args.dir
            .clone()
            .unwrap_or_else(|| format!("depots/{}/{}", manifest.depot_id, manifest.gid)),
    );

    // Delta: manifest anterior explicito o el registro instalado en el
    // destino. Sin registro, el motor verifica en destino sin borrado.
    let previous = if args.no_delta {
        None
    } else if let Some(path) = &args.previous_manifest {
        match depotdownloader_mod::delta::load_previous_manifest_file(std::path::Path::new(path)) {
            Ok(mut prev) => {
                if prev.filenames_encrypted {
                    match depot_key {
                        Some(key) => {
                            for file in &mut prev.files {
                                match depotdownloader_mod::chunk::decrypt_filename(
                                    &file.filename,
                                    &key,
                                ) {
                                    Ok(name) => file.filename = name,
                                    Err(e) => {
                                        eprintln!("error: descifrar filename anterior: {e}");
                                        return 1;
                                    }
                                }
                            }
                            prev.filenames_encrypted = false;
                        }
                        None => {
                            eprintln!(
                                "error: el manifest anterior trae filenames cifrados y no hay depot key"
                            );
                            return 2;
                        }
                    }
                }
                Some(prev)
            }
            Err(e) => {
                eprintln!("error: {e}");
                return 1;
            }
        }
    } else {
        depotdownloader_mod::delta::load_installed_manifest(&output_dir, manifest.depot_id)
    };
    let branch_name = if workshop {
        "workshop".to_string()
    } else {
        args.branch.clone().unwrap_or_else(|| "public".into())
    };

    // Cancelacion ya armada arriba (cubre CM + descarga).
    let json_progress = args.json_progress;
    let last_emit = std::sync::Mutex::new(Instant::now() - Duration::from_secs(1));
    let started = Instant::now();
    let last_bytes = AtomicU64::new(0);
    let request = DownloadRequest {
        app_id: effective_app,
        manifest,
        depot_key,
        output_dir,
        max_concurrent: args.max_downloads,
        cdn_base,
        cdn_bases,
        cdn_auth_token,
        validate: args.validate,
        previous,
        branch: branch_name,
        delta: !args.no_delta,
        delete_obsolete: !args.no_delete,
        record_installed: true,
    };
    let result = depotdownloader_mod::download(&request, &cancel, &|event| match event {
        ProgressEvent::Started {
            total_bytes,
            total_chunks,
            skipped_chunks,
        } => {
            if json_progress {
                println!(
                    "{{\"event\":\"started\",\"total_bytes\":{total_bytes},\"total_chunks\":{total_chunks},\"skipped_chunks\":{skipped_chunks}}}"
                );
            } else {
                println!(
                    "Descargando {total_chunks} chunks ({total_bytes} bytes), {skipped_chunks} ya en disco"
                );
            }
            let _ = std::io::stdout().flush();
        }
        ProgressEvent::ChunkCompleted {
            done_bytes,
            total_bytes,
            done_chunks,
            total_chunks,
        } => {
            let mut last = last_emit.lock().unwrap();
            if last.elapsed() < Duration::from_millis(100) && done_bytes < total_bytes {
                return;
            }
            *last = Instant::now();
            let prev = last_bytes.swap(done_bytes, Ordering::Relaxed);
            let _ = prev;
            let pct = if total_bytes > 0 {
                done_bytes as f64 * 100.0 / total_bytes as f64
            } else {
                100.0
            };
            let speed = done_bytes as f64 / started.elapsed().as_secs_f64().max(0.001);
            if json_progress {
                println!(
                    "{{\"event\":\"progress\",\"done_bytes\":{done_bytes},\"total_bytes\":{total_bytes},\"done_chunks\":{done_chunks},\"total_chunks\":{total_chunks},\"bytes_per_sec\":{speed:.0}}}"
                );
            } else {
                println!(
                    "{pct:.1}%  {done_bytes}/{total_bytes} bytes  chunks {done_chunks}/{total_chunks}  {:.1} MiB/s",
                    speed / 1048576.0
                );
            }
            let _ = std::io::stdout().flush();
        }
        ProgressEvent::DeltaReuse {
            reused_chunks,
            total_reusable,
        } => {
            if json_progress {
                println!(
                    "{{\"event\":\"delta_reuse\",\"reused_chunks\":{reused_chunks},\"total_reusable\":{total_reusable}}}"
                );
                let _ = std::io::stdout().flush();
            }
        }
        ProgressEvent::FileCompleted { .. } => {}
    });

    match result {
        Ok(report) => {
            if json_progress {
                println!(
                    "{{\"event\":\"done\",\"downloaded_bytes\":{},\"total_bytes\":{},\"chunks_downloaded\":{},\"chunks_skipped\":{},\"files_completed\":{},\"chunks_reused_delta\":{},\"bytes_saved\":{},\"files_unchanged\":{},\"files_added\":{},\"files_changed\":{},\"files_removed\":{},\"removal_errors\":{},\"delta_used\":{},\"previous_gid\":{}}}",
                    report.downloaded_bytes,
                    report.total_bytes,
                    report.chunks_downloaded,
                    report.chunks_skipped,
                    report.files_completed,
                    report.chunks_reused_delta,
                    report.bytes_saved,
                    report.files_unchanged,
                    report.files_added,
                    report.files_changed,
                    report.files_removed,
                    report.removal_errors.len(),
                    report.delta_used,
                    report
                        .previous_gid
                        .map(|g| g.to_string())
                        .unwrap_or_else(|| "null".into())
                );
            } else {
                println!(
                    "Listo: {} archivos, {} chunks descargados, {} reusados ({} delta, {} bytes ahorrados), {} sin cambios, {} obsoletos borrados, en {:.1}s",
                    report.files_completed,
                    report.chunks_downloaded,
                    report.chunks_skipped,
                    report.chunks_reused_delta,
                    report.bytes_saved,
                    report.files_unchanged,
                    report.files_removed,
                    started.elapsed().as_secs_f64()
                );
                for err in &report.removal_errors {
                    eprintln!("aviso: {err}");
                }
            }
            0
        }
        Err(Error::Cancelled) => {
            eprintln!("Cancelado. El progreso queda guardado para reanudar.");
            3
        }
        Err(e) => {
            eprintln!("error: {e}");
            exit_code(&e)
        }
    }
}

/// Cancelación desde el arranque (cubre login y descarga): Ctrl+C, o
/// línea `cancel` por stdin cuando stdin no es la terminal (en sidecar
/// también el EOF). El hilo lector no se arma si stdin es la terminal:
/// competiría por las teclas con el prompt sin eco en la terminal de
/// control.
fn setup_cancel(sidecar: bool) -> CancelToken {
    let cancel = CancelToken::new();
    {
        let cancel = cancel.clone();
        let _ = ctrlc::set_handler(move || cancel.cancel());
    }
    if sidecar || !stdin_is_tty() {
        let cancel = cancel.clone();
        std::thread::spawn(move || {
            let stdin = std::io::stdin();
            for line in stdin.lock().lines() {
                match line {
                    Ok(l) if l.trim() == "cancel" => {
                        cancel.cancel();
                        break;
                    }
                    Ok(_) => continue,
                    Err(_) => break,
                }
            }
            if sidecar {
                cancel.cancel();
            }
        });
    }
    cancel
}

/// Modos sin descarga: `-login-only` (verifica y guarda la sesión),
/// `-logout` y `-auth-status` (locales, sin red). Salida humana o un
/// objeto JSON con `--json-progress`; nunca valores secretos.
fn run_auth_mode(args: &depotdownloader_mod::cli::CliArgs, mode: AuthMode) -> i32 {
    use depotdownloader_mod::auth::SessionStore;
    let store = SessionStore::from_env_or_default();
    let json = args.json_progress;
    match mode {
        AuthMode::Status => {
            let statuses = match &args.username {
                Some(account) => match store.status(account) {
                    Ok(Some(s)) => vec![s],
                    Ok(None) => Vec::new(),
                    Err(e) => {
                        eprintln!("error: {e}");
                        return exit_code(&e);
                    }
                },
                None => match store.statuses() {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("error: {e}");
                        return exit_code(&e);
                    }
                },
            };
            if json {
                let accounts: Vec<_> = statuses
                    .iter()
                    .map(|s| {
                        serde_json::json!({"account": s.account,
                            "has_refresh_token": s.has_refresh_token,
                            "has_guard_data": s.has_guard_data,
                            "steam_id": s.steam_id})
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::json!({"event":"auth_status",
                        "session_file": store.path().display().to_string(),
                        "accounts": accounts})
                );
            } else if statuses.is_empty() {
                match &args.username {
                    Some(account) => {
                        println!("Sin sesion guardada para {account} ({}).", store.path().display())
                    }
                    None => println!("Sin sesiones guardadas ({}).", store.path().display()),
                }
            } else {
                for s in &statuses {
                    println!(
                        "{}: refresh_token {} guard_data {} steam_id {}",
                        s.account,
                        if s.has_refresh_token { "presente" } else { "ausente" },
                        if s.has_guard_data { "presente" } else { "ausente" },
                        s.steam_id
                            .map(|id| id.to_string())
                            .unwrap_or_else(|| "-".into())
                    );
                }
                println!("Almacen: {}", store.path().display());
            }
            0
        }
        AuthMode::Logout => {
            let outcome = match &args.username {
                Some(account) => store.logout(account),
                None => store.logout_all(),
            };
            match outcome {
                Ok(o) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::json!({"event":"logout",
                                "account": args.username,
                                "existed": o.existed,
                                "had_refresh_token": o.had_refresh_token,
                                "had_guard_data": o.had_guard_data,
                                "accounts_removed": o.accounts_removed,
                                "file_removed": o.file_removed})
                        );
                    } else if !o.existed {
                        match &args.username {
                            Some(account) => println!("No habia sesion guardada para {account}."),
                            None => println!("No habia sesiones guardadas."),
                        }
                    } else {
                        match &args.username {
                            Some(account) => println!(
                                "Sesion local de {account} borrada (refresh token y guard_data)."
                            ),
                            None => println!(
                                "Sesiones locales borradas: {} cuenta(s) (refresh token y guard_data).",
                                o.accounts_removed
                            ),
                        }
                    }
                    0
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    exit_code(&e)
                }
            }
        }
        AuthMode::LoginOnly => {
            #[cfg(feature = "cm")]
            {
                let sidecar = depotdownloader_mod::auth::sidecar_mode();
                let cancel = setup_cancel(sidecar);
                let auth = depotdownloader_mod::cm::AuthOptions {
                    username: args.username.clone(),
                    // login_only fuerza remember: dejar la sesion guardada
                    // es el sentido del modo.
                    remember_password: true,
                    no_mobile: args.no_mobile,
                    login_id: args.login_id,
                    sidecar,
                    qr: args.qr,
                    on_qr_challenge: args.qr.then(|| qr_challenge_callback(json)),
                };
                match depotdownloader_mod::cm::login_only(&auth, &cancel) {
                    Ok(o) => {
                        if json {
                            println!(
                                "{}",
                                serde_json::json!({"event":"login",
                                    "account": o.account,
                                    "steam_id": o.steam_id,
                                    "via": o.via,
                                    "token_saved": o.token_saved,
                                    "session_file": store.path().display().to_string()})
                            );
                        } else {
                            println!(
                                "Sesion iniciada para {} (via {}, steam_id {}); refresh token guardado en {}.",
                                o.account,
                                o.via,
                                o.steam_id
                                    .map(|id| id.to_string())
                                    .unwrap_or_else(|| "-".into()),
                                store.path().display()
                            );
                        }
                        0
                    }
                    Err(Error::Cancelled) => {
                        eprintln!("Cancelado durante el login.");
                        3
                    }
                    Err(e) => {
                        eprintln!("error: {e}");
                        exit_code(&e)
                    }
                }
            }
            #[cfg(not(feature = "cm"))]
            {
                eprintln!(
                    "error: no implementado en este build (sin feature cm): -login-only \
                     necesita la sesion CM. -logout y -auth-status si funcionan."
                );
                4
            }
        }
    }
}

#[cfg(unix)]
fn stdin_is_tty() -> bool {
    // SAFETY: isatty sobre fd 0, sin efectos secundarios.
    unsafe { libc::isatty(0) == 1 }
}

#[cfg(windows)]
fn stdin_is_tty() -> bool {
    #[allow(non_camel_case_types)]
    type HANDLE = *mut core::ffi::c_void;
    extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> HANDLE;
        fn GetConsoleMode(handle: HANDLE, mode: *mut u32) -> i32;
    }
    // SAFETY: consultas de solo lectura sobre stdin.
    unsafe {
        let handle = GetStdHandle(0xFFFF_FFF6);
        let mut mode: u32 = 0;
        !handle.is_null() && GetConsoleMode(handle, &mut mode) != 0
    }
}

#[cfg(not(any(unix, windows)))]
fn stdin_is_tty() -> bool {
    false
}

fn exit_code(e: &Error) -> i32 {
    match e {
        Error::Config(_) => 2,
        Error::Cancelled => 3,
        Error::NotImplemented(_) => 4,
        Error::Auth(_) => 5,
        _ => 1,
    }
}

/// Descarga legacy de Workshop con el mismo contrato de salida que el
/// camino depot: progreso humano con NN.N% (lo parsea BlueStar) o JSON
/// lines con --json-progress. La file_url nunca se imprime.
#[cfg_attr(not(feature = "cm"), allow(dead_code))]
fn download_legacy_cli(
    file_url: &str,
    filename: &str,
    output_dir: &std::path::Path,
    file_size: u64,
    cancel: &CancelToken,
    json_progress: bool,
) -> i32 {
    let started = Instant::now();
    let last_emit = std::sync::Mutex::new(Instant::now() - Duration::from_secs(1));
    if json_progress {
        println!(
            "{{\"event\":\"started\",\"total_bytes\":{file_size},\"total_chunks\":1,\"skipped_chunks\":0}}"
        );
        let _ = std::io::stdout().flush();
    }
    let result = depotdownloader_mod::workshop::download_legacy(
        file_url,
        filename,
        output_dir,
        file_size,
        cancel,
        &|done, total| {
            let mut last = last_emit.lock().unwrap();
            if last.elapsed() < Duration::from_millis(100) && (total == 0 || done < total) {
                return;
            }
            *last = Instant::now();
            let pct = if total > 0 {
                done as f64 * 100.0 / total as f64
            } else {
                0.0
            };
            let speed = done as f64 / started.elapsed().as_secs_f64().max(0.001);
            if json_progress {
                println!(
                    "{{\"event\":\"progress\",\"done_bytes\":{done},\"total_bytes\":{total},\"done_chunks\":{},\"total_chunks\":1,\"bytes_per_sec\":{speed:.0}}}",
                    if total > 0 && done >= total { 1 } else { 0 }
                );
            } else if total > 0 {
                println!(
                    "{pct:.1}%  {done}/{total} bytes  {:.1} MiB/s",
                    speed / 1048576.0
                );
            } else {
                println!("{done} bytes  {:.1} MiB/s", speed / 1048576.0);
            }
            let _ = std::io::stdout().flush();
        },
    );
    match result {
        Ok(report) => {
            if json_progress {
                println!(
                    "{{\"event\":\"done\",\"downloaded_bytes\":{},\"total_bytes\":{},\"chunks_downloaded\":1,\"chunks_skipped\":0,\"files_completed\":1}}",
                    report.bytes, report.bytes
                );
            } else {
                println!(
                    "100.0%  Listo: {} ({} bytes) en {:.1}s",
                    report.path.display(),
                    report.bytes,
                    started.elapsed().as_secs_f64()
                );
            }
            0
        }
        Err(Error::Cancelled) => {
            eprintln!("Cancelado. No queda archivo parcial.");
            3
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

/// Desenvuelve el zip en el que el CDN sirve el manifest, si aplica.
#[cfg(feature = "cm")]
fn unwrap_manifest(data: &[u8]) -> Result<Vec<u8>, Error> {
    depotdownloader_mod::cm::unwrap_manifest_container(data)
}

#[cfg(not(feature = "cm"))]
fn unwrap_manifest(data: &[u8]) -> Result<Vec<u8>, Error> {
    depotdownloader_mod::manifest::unwrap_manifest_container(data)
}
