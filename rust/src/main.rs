//! Binario CLI compatible. Salidas: 0 ok, 1 error, 2 uso/config,
//! 3 cancelado, 4 camino no implementado todavia (nunca exito falso).

use depotdownloader_mod::cli::{parse_args, HELP};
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
    if args.app_id.is_none() {
        eprintln!("error: falta -app <id> (ver --help)");
        return 2;
    }

    // Caminos que requieren sesion CM de Steam (auth anonima/usuario,
    // PICS, request codes, pubfile/ugc): fase siguiente, error honesto.
    if args.manifest_file.is_none() {
        let what = if args.pubfile.is_some() || args.ugc.is_some() {
            "descarga Workshop (-pubfile/-ugc) sin manifest local"
        } else {
            "descarga sin -manifestfile (requiere sesion CM: auth, PICS, manifest request code)"
        };
        eprintln!(
            "error: no implementado todavia en el motor Rust: {what}. \
             Camino disponible hoy: -manifestfile + -depotkeys + DDM_CDN_BASE."
        );
        return 4;
    }

    let manifest_path = args.manifest_file.clone().unwrap();
    let data = match std::fs::read(&manifest_path) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("error: leer manifest {manifest_path}: {e}");
            return 1;
        }
    };
    let mut manifest = match parse_manifest(&data) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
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

    // Depot key: archivo -depotkeys o entorno. Nunca argv.
    let mut depot_key: Option<[u8; 32]> = None;
    if let Some(keys_file) = &args.depot_keys_file {
        match std::fs::read_to_string(keys_file)
            .map_err(|e| Error::Io(format!("leer depotkeys {keys_file}: {e}")))
            .and_then(|text| parse_depotkeys(&text))
        {
            Ok(keys) => {
                depot_key = keys
                    .into_iter()
                    .find(|(id, _)| *id == manifest.depot_id)
                    .map(|(_, k)| k);
                if depot_key.is_none() {
                    eprintln!(
                        "aviso: {keys_file} no trae clave para el depot {}",
                        manifest.depot_id
                    );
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

    let cdn_base = match std::env::var("DDM_CDN_BASE") {
        Ok(v) if !v.trim().is_empty() => v,
        _ if args.use_lancache => "http://lancache.steamcontent.com".to_string(),
        _ => {
            eprintln!(
                "error: no implementado todavia: descubrimiento de CDN sin sesion CM. \
                 Defini DDM_CDN_BASE (fixture/LanCache) o usa -use-lancache."
            );
            return 4;
        }
    };
    let output_dir = PathBuf::from(
        args.dir
            .clone()
            .unwrap_or_else(|| format!("depots/{}/{}", manifest.depot_id, manifest.gid)),
    );

    // Cancelacion: Ctrl+C y linea "cancel" por stdin. EOF de stdin NO
    // cancela en modo CLI interactivo (el usuario puede cerrar stdin);
    // en modo sidecar (DDM_SIDECAR=1, lo setea el supervisor que nos
    // spawnea) EOF si cancela: si el padre muere, el pipe se cierra y
    // el motor no queda huerfano descargando.
    let cancel = CancelToken::new();
    {
        let cancel = cancel.clone();
        let _ = ctrlc::set_handler(move || cancel.cancel());
    }
    {
        let cancel = cancel.clone();
        let sidecar = std::env::var("DDM_SIDECAR").map(|v| v == "1").unwrap_or(false);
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

    let json_progress = args.json_progress;
    let last_emit = std::sync::Mutex::new(Instant::now() - Duration::from_secs(1));
    let started = Instant::now();
    let last_bytes = AtomicU64::new(0);
    let request = DownloadRequest {
        app_id: args.app_id.unwrap_or(0),
        manifest,
        depot_key,
        output_dir,
        max_concurrent: args.max_downloads,
        cdn_base,
        validate: args.validate,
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
        ProgressEvent::FileCompleted { .. } => {}
    });

    match result {
        Ok(report) => {
            if json_progress {
                println!(
                    "{{\"event\":\"done\",\"downloaded_bytes\":{},\"total_bytes\":{},\"chunks_downloaded\":{},\"chunks_skipped\":{},\"files_completed\":{}}}",
                    report.downloaded_bytes,
                    report.total_bytes,
                    report.chunks_downloaded,
                    report.chunks_skipped,
                    report.files_completed
                );
            } else {
                println!(
                    "Listo: {} archivos, {} chunks descargados, {} reusados, en {:.1}s",
                    report.files_completed,
                    report.chunks_downloaded,
                    report.chunks_skipped,
                    started.elapsed().as_secs_f64()
                );
            }
            0
        }
        Err(Error::Cancelled) => {
            eprintln!("Cancelado. El progreso queda guardado para reanudar.");
            3
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}
