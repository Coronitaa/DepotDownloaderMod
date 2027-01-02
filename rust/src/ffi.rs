//! FFI C embebible. Contrato en `include/depotdownloader_mod.h`.
//! Todo puntero que entra se valida; ningun panic cruza la frontera
//! (catch_unwind). Nunca hay secretos por argv (no hay argv).
//!
//! Dos formas de request para `ddm_download_json`:
//! - Con `manifest_file`: camino historico (manifest local + `cdn_base`
//!   obligatoria). `branch_password`/`username`/`pubfile`/`ugc` se
//!   rechazan: sin resolucion CM no hay donde usarlos y aceptarlos en
//!   silencio seria fingir.
//! - Sin `manifest_file`: resolucion CM (feature `cm`, default ON) y
//!   descarga con el mismo motor. Depot con `app_id` (branch incluida,
//!   protegida o no) o Workshop con `pubfile`/`ugc` (`app_id` opcional
//!   en `pubfile`: sale del item). Con `username` la sesion es con
//!   cuenta; sin el, anonima. Antes del evento `started` se emite
//!   `resolved` sin secretos. Sin la feature `cm` este camino sale
//!   `NotImplemented` (codigo 4).
//!
//! Password de cuenta NUNCA por JSON: un campo `password` se rechaza
//! sin filtrar su valor. La cuenta entra por sesion guardada (refresh
//! token del almacen), `DDM_PASSWORD` o `DDM_PASSWORD_FILE` del proceso
//! anfitrion; el FFI no hace prompts (semantica sidecar: Guard solo por
//! confirmacion en la app o `DDM_GUARD_CODE`). `branch_password` sigue
//! aceptandose en el JSON en proceso por compatibilidad con el
//! contrato existente; si falta, se lee de `DDM_BRANCH_PASSWORD` o
//! `DDM_BRANCH_PASSWORD_FILE`. Ningun secreto va a logs, errores ni
//! eventos.
//!
//! Un campo opcional en `null` equivale a omitirlo.

use crate::engine::{CancelToken, DownloadRequest, ProgressEvent};
use crate::manifest::{parse_depotkeys, parse_hex_key, parse_manifest, Manifest};
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::PathBuf;
use std::sync::Mutex;

pub type ProgressCallback =
    Option<extern "C" fn(event_json: *const c_char, user_data: *mut c_void)>;

#[no_mangle]
pub extern "C" fn ddm_version() -> *const c_char {
    static VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "\0");
    VERSION.as_ptr() as *const c_char
}

#[no_mangle]
pub extern "C" fn ddm_cancel_token_new() -> *mut c_void {
    Box::into_raw(Box::new(CancelToken::new())) as *mut c_void
}

/// # Safety
/// `token` debe venir de `ddm_cancel_token_new` y seguir vivo.
#[no_mangle]
pub unsafe extern "C" fn ddm_cancel_token_cancel(token: *mut c_void) {
    if !token.is_null() {
        (*(token as *const CancelToken)).cancel();
    }
}

/// # Safety
/// `token` debe venir de `ddm_cancel_token_new`; no usar despues.
#[no_mangle]
pub unsafe extern "C" fn ddm_cancel_token_free(token: *mut c_void) {
    if !token.is_null() {
        drop(Box::from_raw(token as *mut CancelToken));
    }
}

/// Request CM ya validado. Sin `Debug`: trae secretos (`branch_password`,
/// depot key de override) que no deben aparecer ni en un panic de test.
#[cfg_attr(not(feature = "cm"), allow(dead_code))]
struct CmRequest {
    /// Requerido para depot; opcional en Workshop `-pubfile`.
    app_id: Option<u32>,
    username: Option<String>,
    remember_password: bool,
    no_mobile: bool,
    login_id: Option<u32>,
    qr: bool,
    pubfile: Option<u64>,
    ugc: Option<u64>,
    depot_id: Option<u32>,
    branch: String,
    manifest_id: Option<u64>,
    output_dir: String,
    max_concurrent: usize,
    validate: bool,
    delta: bool,
    delete_obsolete: bool,
    record_installed: bool,
    /// En proceso, via JSON. Nunca loguear ni incluir en errores.
    branch_password: Option<String>,
    /// Override de la depot key que resuelva CM.
    depot_key_override: Option<[u8; 32]>,
    /// Override: unica base CDN en vez de las descubiertas por CM.
    cdn_base_override: Option<String>,
    previous_manifest_file: Option<String>,
    /// Archivo de claves provistas (`depotId;hexKey` por linea), como
    /// `-depotkeys` del CLI. `depot_key_hex` tiene precedencia.
    depot_keys_file: Option<String>,
}

/// Campo presente y no `null` (`null` = omitido, como serializan
/// muchos hosts los opcionales).
fn present<'a>(req: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    req.get(key).filter(|v| !v.is_null())
}

fn config_err(message: String) -> crate::Error {
    crate::Error::Config(message)
}

fn opt_string(req: &serde_json::Value, key: &str) -> Result<Option<String>, crate::Error> {
    match present(req, key) {
        None => Ok(None),
        Some(v) => v
            .as_str()
            .map(|s| Some(s.to_string()))
            .ok_or_else(|| config_err(format!("request: {key} debe ser string"))),
    }
}

fn opt_non_empty_string(
    req: &serde_json::Value,
    key: &str,
) -> Result<Option<String>, crate::Error> {
    match opt_string(req, key)? {
        Some(s) if s.trim().is_empty() => {
            Err(config_err(format!("request: {key} no puede ser vacio")))
        }
        other => Ok(other),
    }
}

fn opt_positive_u64(req: &serde_json::Value, key: &str) -> Result<Option<u64>, crate::Error> {
    match present(req, key) {
        None => Ok(None),
        Some(v) => match v.as_u64() {
            Some(n) if n > 0 => Ok(Some(n)),
            _ => Err(config_err(format!(
                "request: {key} debe ser un entero mayor que 0"
            ))),
        },
    }
}

fn opt_positive_u32(req: &serde_json::Value, key: &str) -> Result<Option<u32>, crate::Error> {
    match opt_positive_u64(req, key)? {
        None => Ok(None),
        Some(n) => u32::try_from(n)
            .map(Some)
            .map_err(|_| config_err(format!("request: {key} fuera de rango"))),
    }
}

fn opt_bool(req: &serde_json::Value, key: &str, default: bool) -> Result<bool, crate::Error> {
    match present(req, key) {
        None => Ok(default),
        Some(v) => v
            .as_bool()
            .ok_or_else(|| config_err(format!("request: {key} debe ser booleano"))),
    }
}

/// Parsea y valida el request CM (sin red). Los mensajes de error nunca
/// incluyen valores de campos secretos.
fn parse_cm_request(req: &serde_json::Value) -> Result<CmRequest, crate::Error> {
    // La password de cuenta nunca viaja por JSON (quedaria en memoria
    // del host serializada, logs de request, etc.): sesion guardada,
    // DDM_PASSWORD o DDM_PASSWORD_FILE. Sin eco del valor.
    if present(req, "password").is_some() {
        return Err(config_err(
            "request: password no se acepta por JSON; la cuenta entra por sesion \
             guardada, DDM_PASSWORD o DDM_PASSWORD_FILE (login previo con \
             -login-only -username <cuenta> -remember-password)"
                .into(),
        ));
    }
    let qr = opt_bool(req, "qr", false)?;
    let pubfile = opt_positive_u64(req, "pubfile")?;
    let ugc = opt_positive_u64(req, "ugc")?;
    let workshop = pubfile.is_some() || ugc.is_some();
    let app_id = opt_positive_u32(req, "app_id")?;
    if app_id.is_none() && !workshop {
        return Err(config_err(
            "request sin app_id (ni manifest_file, pubfile o ugc)".into(),
        ));
    }
    let username = match opt_non_empty_string(req, "username")? {
        Some(u) if u.chars().any(|c| c.is_control() || c.is_whitespace()) => {
            return Err(config_err(
                "request: username con espacios o caracteres de control".into(),
            ))
        }
        other => other,
    };
    if qr && username.is_some() {
        return Err(config_err(
            "request: qr no se combina con username; la cuenta sale del escaneo".into(),
        ));
    }
    let output_dir = opt_non_empty_string(req, "output_dir")?
        .ok_or_else(|| config_err("request sin output_dir".into()))?;
    let branch = match opt_non_empty_string(req, "branch")? {
        Some(b) if b.chars().any(|c| c.is_control()) => {
            return Err(config_err(
                "request: branch con caracteres de control".into(),
            ))
        }
        Some(b) => b,
        None => "public".to_string(),
    };
    // Password vacia = sin password (mismo criterio que BranchPassword).
    let branch_password = opt_string(req, "branch_password")?.filter(|s| !s.is_empty());
    if workshop {
        // Workshop no tiene branch ni manifest puntual: aceptarlos en
        // silencio seria fingir que aplican.
        if branch != "public" || branch_password.is_some() {
            return Err(config_err(
                "request: branch/branch_password no aplican a Workshop (pubfile/ugc)".into(),
            ));
        }
        if present(req, "manifest_id").is_some() {
            return Err(config_err(
                "request: manifest_id no aplica a Workshop (pubfile/ugc)".into(),
            ));
        }
    }
    let max_concurrent = match opt_positive_u64(req, "max_concurrent")? {
        None => crate::engine::DEFAULT_MAX_CONCURRENT,
        Some(n) => usize::try_from(n)
            .map_err(|_| config_err("request: max_concurrent fuera de rango".into()))?,
    };
    let depot_key_override = match opt_string(req, "depot_key_hex")? {
        None => None,
        Some(hex_key) => Some(parse_hex_key(&hex_key)?),
    };
    let cdn_base_override = match opt_non_empty_string(req, "cdn_base")? {
        None => None,
        Some(base) if base.starts_with("https://") || base.starts_with("http://") => Some(base),
        // Sin eco del valor: una base podria traer token en la query.
        Some(_) => {
            return Err(config_err(
                "request: cdn_base debe empezar con http:// o https://".into(),
            ))
        }
    };
    Ok(CmRequest {
        app_id,
        username,
        remember_password: opt_bool(req, "remember_password", false)?,
        no_mobile: opt_bool(req, "no_mobile", false)?,
        login_id: opt_positive_u32(req, "login_id")?,
        qr,
        pubfile,
        ugc,
        depot_id: opt_positive_u32(req, "depot_id")?,
        branch,
        manifest_id: opt_positive_u64(req, "manifest_id")?,
        output_dir,
        max_concurrent,
        validate: opt_bool(req, "validate", false)?,
        delta: opt_bool(req, "delta", true)?,
        delete_obsolete: opt_bool(req, "delete_obsolete", true)?,
        record_installed: opt_bool(req, "record_installed", true)?,
        branch_password,
        depot_key_override,
        cdn_base_override,
        previous_manifest_file: opt_non_empty_string(req, "previous_manifest_file")?,
        depot_keys_file: opt_non_empty_string(req, "depot_keys_file")?,
    })
}

/// Evento `resolved`: solo metadatos publicos, jamas depot key, token
/// CDN ni password. `cdn_bases` es la cantidad efectiva (1 si hubo
/// override `cdn_base`).
#[cfg_attr(not(feature = "cm"), allow(dead_code))]
fn resolved_event_json(
    app_id: u32,
    depot_id: u32,
    branch: &str,
    gid: u64,
    cdn_bases: usize,
) -> String {
    serde_json::json!({"event":"resolved","app_id":app_id,"depot_id":depot_id,
        "branch":branch,"gid":gid,"cdn_bases":cdn_bases})
    .to_string()
}

fn decrypt_filenames(manifest: &mut Manifest, key: &[u8; 32]) -> Result<(), crate::Error> {
    for file in &mut manifest.files {
        file.filename = crate::chunk::decrypt_filename(&file.filename, key)?;
        if let Some(target) = &file.linktarget {
            file.linktarget = Some(crate::chunk::decrypt_filename(target, key)?);
        }
    }
    manifest.filenames_encrypted = false;
    Ok(())
}

/// Manifest anterior para delta: explicito o el registro instalado en
/// el destino. `decrypt_key` solo en el camino CM (el camino
/// `manifest_file` conserva su comportamiento historico).
fn load_previous(
    delta: bool,
    previous_manifest_file: Option<&str>,
    output_path: &std::path::Path,
    depot_id: u32,
    decrypt_key: Option<&[u8; 32]>,
) -> Result<Option<Manifest>, crate::Error> {
    if !delta {
        return Ok(None);
    }
    let mut previous = match previous_manifest_file {
        Some(path) => Some(crate::delta::load_previous_manifest_file(
            std::path::Path::new(path),
        )?),
        None => crate::delta::load_installed_manifest(output_path, depot_id),
    };
    if let Some(prev) = &mut previous {
        if prev.filenames_encrypted {
            if let Some(key) = decrypt_key {
                decrypt_filenames(prev, key)?;
            }
        }
    }
    Ok(previous)
}

/// Corre el motor y emite los eventos JSON historicos + `done`.
fn download_and_emit(
    request: &DownloadRequest,
    cancel: &CancelToken,
    emit: &(dyn Fn(&str) + Send + Sync),
) -> Result<(), crate::Error> {
    let report = crate::engine::download(request, cancel, &|event| {
        let json = match event {
            ProgressEvent::Started {
                total_bytes,
                total_chunks,
                skipped_chunks,
            } => serde_json::json!({"event":"started","total_bytes":total_bytes,
                "total_chunks":total_chunks,"skipped_chunks":skipped_chunks}),
            ProgressEvent::ChunkCompleted {
                done_bytes,
                total_bytes,
                done_chunks,
                total_chunks,
            } => serde_json::json!({"event":"progress","done_bytes":done_bytes,
                "total_bytes":total_bytes,"done_chunks":done_chunks,
                "total_chunks":total_chunks}),
            ProgressEvent::DeltaReuse {
                reused_chunks,
                total_reusable,
            } => serde_json::json!({"event":"delta_reuse","reused_chunks":reused_chunks,
                "total_reusable":total_reusable}),
            ProgressEvent::FileCompleted { path } => {
                serde_json::json!({"event":"file_completed","path":path})
            }
        };
        emit(&json.to_string());
    })?;
    emit(
        &serde_json::json!({"event":"done","downloaded_bytes":report.downloaded_bytes,
            "total_bytes":report.total_bytes,"chunks_downloaded":report.chunks_downloaded,
            "chunks_skipped":report.chunks_skipped,"files_completed":report.files_completed,
            "chunks_reused_delta":report.chunks_reused_delta,"bytes_saved":report.bytes_saved,
            "files_unchanged":report.files_unchanged,"files_added":report.files_added,
            "files_changed":report.files_changed,"files_removed":report.files_removed,
            "removal_errors":report.removal_errors,"delta_used":report.delta_used,
            "previous_gid":report.previous_gid})
        .to_string(),
    );
    Ok(())
}

/// Camino historico `manifest_file` + `cdn_base`, sin cambios de
/// comportamiento (salvo `branch_password: null`, que cuenta como
/// omitida en vez de rechazada).
fn run_manifest_json(
    req: &serde_json::Value,
    cancel: &CancelToken,
    emit: &(dyn Fn(&str) + Send + Sync),
) -> Result<(), crate::Error> {
    // Password de cuenta nunca por JSON, tampoco en este camino.
    if present(req, "password").is_some() {
        return Err(config_err(
            "request: password no se acepta por JSON; la cuenta entra por sesion \
             guardada, DDM_PASSWORD o DDM_PASSWORD_FILE"
                .into(),
        ));
    }
    // Con manifest local no hay resolucion CM donde usar cuenta,
    // Workshop ni branch protegida: aceptarlos en silencio seria fingir.
    for key in ["username", "pubfile", "ugc", "branch_password"] {
        if present(req, key).is_some() {
            return Err(crate::Error::NotImplemented(format!(
                "request: {key} requiere resolucion CM (request sin manifest_file)"
            )));
        }
    }
    if opt_bool(req, "qr", false)? {
        return Err(crate::Error::NotImplemented(
            "request: qr requiere resolucion CM (request sin manifest_file)".into(),
        ));
    }
    let get_str = |key: &str| req.get(key).and_then(|v| v.as_str()).map(|s| s.to_string());
    let manifest_path = get_str("manifest_file")
        .ok_or_else(|| crate::Error::Config("request sin manifest_file".into()))?;
    let output_dir = get_str("output_dir")
        .ok_or_else(|| crate::Error::Config("request sin output_dir".into()))?;
    let cdn_base =
        get_str("cdn_base").ok_or_else(|| crate::Error::Config("request sin cdn_base".into()))?;
    let data = std::fs::read(&manifest_path)
        .map_err(|e| crate::Error::Io(format!("leer manifest {manifest_path}: {e}")))?;
    let mut manifest = parse_manifest(&data)?;
    if let Some(depot_id) = req.get("depot_id").and_then(|v| v.as_u64()) {
        if manifest.depot_id == 0 {
            manifest.depot_id = depot_id as u32;
        }
    }
    let depot_key = if let Some(hex_key) = get_str("depot_key_hex") {
        Some(parse_hex_key(&hex_key)?)
    } else if let Some(keys_file) = get_str("depot_keys_file") {
        let text = std::fs::read_to_string(&keys_file)
            .map_err(|e| crate::Error::Io(format!("leer depotkeys {keys_file}: {e}")))?;
        parse_depotkeys(&text)?
            .into_iter()
            .find(|(id, _)| *id == manifest.depot_id)
            .map(|(_, k)| k)
    } else {
        None
    };
    if manifest.filenames_encrypted {
        let key = depot_key.ok_or_else(|| {
            crate::Error::Config("manifest con filenames cifrados requiere depot key".into())
        })?;
        decrypt_filenames(&mut manifest, &key)?;
    }
    let delta = req.get("delta").and_then(|v| v.as_bool()).unwrap_or(true);
    let output_path = PathBuf::from(&output_dir);
    let previous = load_previous(
        delta,
        get_str("previous_manifest_file").as_deref(),
        &output_path,
        manifest.depot_id,
        None,
    )?;
    let request = DownloadRequest {
        app_id: req.get("app_id").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
        manifest,
        depot_key,
        output_dir: PathBuf::from(output_dir),
        max_concurrent: req
            .get("max_concurrent")
            .and_then(|v| v.as_u64())
            .unwrap_or(crate::engine::DEFAULT_MAX_CONCURRENT as u64)
            as usize,
        cdn_base,
        cdn_bases: Vec::new(),
        cdn_auth_token: None,
        validate: req
            .get("validate")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        previous,
        branch: get_str("branch").unwrap_or_else(|| "public".into()),
        delta,
        delete_obsolete: req
            .get("delete_obsolete")
            .and_then(|v| v.as_bool())
            .unwrap_or(true),
        record_installed: req
            .get("record_installed")
            .and_then(|v| v.as_bool())
            .unwrap_or(true),
    };
    download_and_emit(&request, cancel, emit)
}

/// Claves provistas del request (`depot_keys_file`), leidas antes de
/// tocar la red para fallar rapido si el archivo no esta.
#[cfg_attr(not(feature = "cm"), allow(dead_code))]
fn load_provided_keys(req: &CmRequest) -> Result<Vec<(u32, [u8; 32])>, crate::Error> {
    match &req.depot_keys_file {
        None => Ok(Vec::new()),
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .map_err(|e| crate::Error::Io(format!("leer depotkeys {path}: {e}")))?;
            parse_depotkeys(&text)
        }
    }
}

/// Descarga un depot ya resuelto por CM (normal o de Workshop) con el
/// motor comun y emite `resolved` + eventos historicos. La depot key
/// efectiva: `depot_key_hex` > `depot_keys_file` (por depot o por app)
/// > la que resolvio CM.
#[cfg(feature = "cm")]
fn download_resolved(
    req: &mut CmRequest,
    provided_keys: &[(u32, [u8; 32])],
    resolved: crate::cm::ResolvedDepot,
    cancel: &CancelToken,
    emit: &(dyn Fn(&str) + Send + Sync),
) -> Result<(), crate::Error> {
    if cancel.is_cancelled() {
        return Err(crate::Error::Cancelled);
    }
    let depot_key = req
        .depot_key_override
        .or_else(|| {
            crate::workshop::pick_provided_key(provided_keys, resolved.depot_id, resolved.app_id)
        })
        .or(resolved.depot_key);
    let mut manifest = resolved.manifest;
    if manifest.depot_id == 0 {
        manifest.depot_id = resolved.depot_id;
    } else if manifest.depot_id != resolved.depot_id {
        return Err(crate::Error::Manifest(format!(
            "manifest resuelto es del depot {} y CM resolvio el depot {}",
            manifest.depot_id, resolved.depot_id
        )));
    }
    if manifest.gid == 0 {
        manifest.gid = resolved.gid;
    } else if manifest.gid != resolved.gid {
        return Err(crate::Error::Manifest(format!(
            "manifest resuelto tiene gid {} y CM resolvio el gid {}",
            manifest.gid, resolved.gid
        )));
    }
    if manifest.filenames_encrypted {
        let key = depot_key.ok_or_else(|| {
            crate::Error::Config("manifest con filenames cifrados requiere depot key".into())
        })?;
        decrypt_filenames(&mut manifest, &key)?;
    }
    // Override cdn_base: unica base, sin token de cuenta (como
    // DDM_CDN_BASE en el CLI). Sin override: bases descubiertas.
    let (cdn_base, cdn_bases, cdn_auth_token, effective_bases) = match req.cdn_base_override.take()
    {
        Some(base) => (base, Vec::new(), None, 1usize),
        None if resolved.cdn_bases.is_empty() => {
            return Err(crate::Error::Network(
                "resolucion CM sin servidores CDN".into(),
            ))
        }
        None => {
            let count = resolved.cdn_bases.len();
            (
                String::new(),
                resolved.cdn_bases,
                resolved.cdn_auth_token,
                count,
            )
        }
    };
    let output_path = PathBuf::from(&req.output_dir);
    let previous = load_previous(
        req.delta,
        req.previous_manifest_file.as_deref(),
        &output_path,
        resolved.depot_id,
        depot_key.as_ref(),
    )?;
    emit(&resolved_event_json(
        resolved.app_id,
        resolved.depot_id,
        &resolved.branch,
        resolved.gid,
        effective_bases,
    ));
    let request = DownloadRequest {
        app_id: resolved.app_id,
        manifest,
        depot_key,
        output_dir: output_path,
        max_concurrent: req.max_concurrent,
        cdn_base,
        cdn_bases,
        cdn_auth_token,
        validate: req.validate,
        previous,
        branch: resolved.branch,
        delta: req.delta,
        delete_obsolete: req.delete_obsolete,
        record_installed: req.record_installed,
    };
    download_and_emit(&request, cancel, emit)
}

/// Camino CM: depot (anonimo o con cuenta, branch protegida incluida)
/// o Workshop (`pubfile`/`ugc`, legacy o depot), sobre la misma costura
/// de sesion que el CLI. Sin prompts: la cuenta entra por sesion
/// guardada o `DDM_PASSWORD`/`DDM_PASSWORD_FILE` del proceso anfitrion
/// (semantica sidecar) y la password de branch por el JSON en proceso
/// (compatibilidad) o `DDM_BRANCH_PASSWORD`/`DDM_BRANCH_PASSWORD_FILE`.
#[cfg_attr(not(feature = "cm"), allow(unused_mut, unused_variables))]
fn run_cm_json(
    mut req: CmRequest,
    cancel: &CancelToken,
    emit: &(dyn Fn(&str) + Send + Sync),
) -> Result<(), crate::Error> {
    // Cancelado antes de arrancar: ni red ni disco, con o sin feature cm.
    if cancel.is_cancelled() {
        return Err(crate::Error::Cancelled);
    }
    #[cfg(not(feature = "cm"))]
    {
        let _ = emit;
        Err(crate::Error::NotImplemented(
            "resolucion CM por FFI requiere la feature cm (default); \
             este build es --no-default-features: usar manifest_file + cdn_base"
                .into(),
        ))
    }
    #[cfg(feature = "cm")]
    {
        let provided_keys = load_provided_keys(&req)?;
        // Challenge QR -> evento qr_challenge al host en vivo. El
        // callback del motor es 'static: canal + hilo forwarder con
        // scope sobre `emit` (ver mas abajo no hace falta: el hilo se
        // une al salir de este bloque via Drop del sender en auth).
        let (qr_tx, qr_rx) = std::sync::mpsc::channel::<String>();
        let qr_forwarder = {
            // SAFETY de vida: el hilo se une antes de que `emit` deje
            // de ser valido porque auth (dueño del sender) muere en
            // este bloque y esperamos el join al final del camino CM
            // en los retornos... ver nota: para no depender de eso,
            // el forwarder usa un puntero crudo solo mientras el
            // sender vive; el join ocurre en `QrForwarder::drop`.
            struct QrForwarder(Option<std::thread::JoinHandle<()>>);
            impl Drop for QrForwarder {
                fn drop(&mut self) {
                    if let Some(h) = self.0.take() {
                        let _ = h.join();
                    }
                }
            }
            struct EmitPtr(usize, usize);
            // SAFETY: el puntero solo se usa en el hilo forwarder,
            // que se une (Drop del guard) antes de que `emit`
            // deje de ser valido; el callback es Send+Sync.
            unsafe impl Send for EmitPtr {}
            impl EmitPtr {
                fn call(&self, json: &str) {
                    // SAFETY: ver arriba; el puntero viene de un
                    // `&(dyn Fn(&str) + Send + Sync)` vivo.
                    let f: &(dyn Fn(&str) + Send + Sync) =
                        unsafe { std::mem::transmute((self.0, self.1)) };
                    f(json);
                }
            }
            let (emit_data, emit_vtable): (usize, usize) =
                unsafe { std::mem::transmute(emit) };
            let emit_ptr = EmitPtr(emit_data, emit_vtable);
            let handle = std::thread::spawn(move || {
                while let Ok(url) = qr_rx.recv() {
                    let ascii = crate::cm::render_qr_terminal(&url);
                    let json = serde_json::json!({"event":"qr_challenge",
                        "challenge_url":url,"qr_ascii":ascii})
                    .to_string();
                    // SAFETY: ver arriba; el sender vive en `auth`,
                    // que muere antes que este guard (orden de
                    // declaracion inverso al drop: auth declarado
                    // despues, muere primero, cierra el canal y el
                    // hilo termina; el join es en el Drop del guard).
                    emit_ptr.call(&json);
                }
            });
            QrForwarder(Some(handle))
        };
        let _ = &qr_forwarder;
        let auth = crate::cm::AuthOptions {
            username: req.username.clone(),
            remember_password: req.remember_password,
            no_mobile: req.no_mobile,
            login_id: req.login_id,
            // El host manda: nunca prompt en la terminal del proceso.
            sidecar: true,
            qr: req.qr,
            on_qr_challenge: req.qr.then(|| {
                let tx = qr_tx.clone();
                std::sync::Arc::new(move |url: &str| {
                    let _ = tx.send(url.to_string());
                }) as std::sync::Arc<dyn Fn(&str) + Send + Sync>
            }),
        };
        drop(qr_tx);
        if req.pubfile.is_some() || req.ugc.is_some() {
            let resolution = crate::cm::resolve_workshop(
                req.app_id,
                req.pubfile,
                req.ugc,
                req.depot_id,
                &provided_keys,
                req.depot_key_override,
                &auth,
                cancel,
            )?;
            return match resolution {
                crate::cm::WorkshopResolution::Legacy {
                    app_id,
                    item_id,
                    filename,
                    file_size,
                    file_url,
                } => {
                    // resolved sin la file_url (puede traer token).
                    emit(
                        &serde_json::json!({"event":"resolved","app_id":app_id,
                            "workshop_item":item_id,"legacy":true,
                            "filename":filename,"file_size":file_size})
                        .to_string(),
                    );
                    emit(
                        &serde_json::json!({"event":"started","total_bytes":file_size,
                            "total_chunks":1,"skipped_chunks":0})
                        .to_string(),
                    );
                    let output_path = PathBuf::from(&req.output_dir);
                    let report = crate::workshop::download_legacy(
                        &file_url,
                        &filename,
                        &output_path,
                        file_size,
                        cancel,
                        &|done, total| {
                            emit(
                                &serde_json::json!({"event":"progress",
                                    "done_bytes":done,"total_bytes":total,
                                    "done_chunks":if total > 0 && done >= total {1} else {0},
                                    "total_chunks":1})
                                .to_string(),
                            );
                        },
                    )?;
                    emit(
                        &serde_json::json!({"event":"done",
                            "downloaded_bytes":report.bytes,"total_bytes":report.bytes,
                            "chunks_downloaded":1,"chunks_skipped":0,"files_completed":1})
                        .to_string(),
                    );
                    Ok(())
                }
                crate::cm::WorkshopResolution::Depot(resolved) => {
                    download_resolved(&mut req, &provided_keys, resolved, cancel, emit)
                }
            };
        }
        let app_id = req
            .app_id
            .ok_or_else(|| config_err("request sin app_id (ni pubfile/ugc)".into()))?;
        // Branch password: JSON en proceso (compatibilidad del contrato)
        // o entorno/archivo del anfitrion. Sin prompt.
        let branch_password = match req.branch_password.take() {
            Some(p) => crate::cm::BranchPassword::new(p),
            None => crate::cm::BranchPassword::from_env_or_file()?,
        };
        let resolved = crate::cm::resolve(
            app_id,
            req.depot_id,
            &req.branch,
            req.manifest_id,
            &auth,
            branch_password,
            false,
            cancel,
        )?;
        download_resolved(&mut req, &provided_keys, resolved, cancel, emit)
    }
}

fn run_json(
    request_json: &str,
    cancel: &CancelToken,
    emit: &(dyn Fn(&str) + Send + Sync),
) -> Result<(), crate::Error> {
    let req: serde_json::Value = serde_json::from_str(request_json)
        .map_err(|e| crate::Error::Config(format!("request JSON invalida: {e}")))?;
    if !req.is_object() {
        return Err(crate::Error::Config(
            "request debe ser un objeto JSON".into(),
        ));
    }
    if present(&req, "manifest_file").is_some() {
        run_manifest_json(&req, cancel, emit)
    } else if present(&req, "app_id").is_some()
        || present(&req, "pubfile").is_some()
        || present(&req, "ugc").is_some()
    {
        run_cm_json(parse_cm_request(&req)?, cancel, emit)
    } else {
        Err(crate::Error::Config(
            "request sin manifest_file, app_id, pubfile ni ugc: manifest local \
             (manifest_file + cdn_base) o resolucion CM (app_id/pubfile/ugc + output_dir)"
                .into(),
        ))
    }
}

/// Mapeo error -> codigo de salida FFI (mismo contrato que el CLI):
/// 0 ok, 1 error, 2 config, 3 cancelado, 4 no implementado, 5 auth.
fn exit_code(error: &crate::Error) -> c_int {
    match error {
        crate::Error::Config(_) => 2,
        crate::Error::Cancelled => 3,
        crate::Error::NotImplemented(_) => 4,
        crate::Error::Auth(_) => 5,
        _ => 1,
    }
}

/// Ejecuta una descarga desde un JSON de request. Bloqueante.
/// Devuelve 0 ok, 1 error, 2 config, 3 cancelado, 4 no implementado,
/// 5 fallo de autenticacion. El ultimo error queda en `ddm_last_error`
/// (thread-local). El token cancela tambien durante la resolucion CM.
///
/// # Safety
/// `request_json` debe ser C string UTF-8 valido; `token` puede
/// ser NULL o venir de `ddm_cancel_token_new`; el callback, si existe,
/// recibe C strings validos solo durante la llamada.
#[no_mangle]
pub unsafe extern "C" fn ddm_download_json(
    request_json: *const c_char,
    token: *mut c_void,
    callback: ProgressCallback,
    user_data: *mut c_void,
) -> c_int {
    if request_json.is_null() {
        set_last_error("request_json NULL");
        return 2;
    }
    let request = match CStr::from_ptr(request_json).to_str() {
        Ok(s) => s.to_string(),
        Err(_) => {
            set_last_error("request_json no es UTF-8");
            return 2;
        }
    };
    let cancel = if token.is_null() {
        CancelToken::new()
    } else {
        (*(token as *const CancelToken)).clone()
    };
    // El callback C no es Send/Sync por tipo; se serializa con un Mutex y
    // el puntero viaja como usize para no afirmar Send sobre *mut c_void.
    let cb_state = Mutex::new((callback, user_data as usize));
    let emit = |json: &str| {
        if let Ok(guard) = cb_state.lock() {
            if let (Some(cb), user) = *guard {
                if let Ok(cstr) = CString::new(json) {
                    cb(cstr.as_ptr(), user as *mut c_void);
                }
            }
        }
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_json(&request, &cancel, &emit)
    }));
    match result {
        Ok(Ok(())) => 0,
        Ok(Err(crate::Error::Cancelled)) => {
            set_last_error("cancelado");
            3
        }
        Ok(Err(e)) => {
            set_last_error(&e.to_string());
            exit_code(&e)
        }
        Err(_) => {
            set_last_error("panic interno contenido en la frontera FFI");
            1
        }
    }
}

thread_local! {
    static LAST_ERROR: std::cell::RefCell<CString> =
        std::cell::RefCell::new(CString::new("").unwrap());
}

fn set_last_error(message: &str) {
    LAST_ERROR.with(|cell| {
        *cell.borrow_mut() =
            CString::new(message).unwrap_or_else(|_| CString::new("error").unwrap());
    });
}

/// Ultimo error del hilo actual. El puntero vale hasta la proxima llamada
/// FFI en el mismo hilo; no liberar.
#[no_mangle]
pub extern "C" fn ddm_last_error() -> *const c_char {
    LAST_ERROR.with(|cell| cell.borrow().as_ptr())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> Result<CmRequest, crate::Error> {
        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        parse_cm_request(&value)
    }

    fn expect_config(json: &str) -> String {
        match parse(json) {
            Err(crate::Error::Config(m)) => m,
            Err(e) => panic!(
                "se esperaba Config, vino otro error (codigo {})",
                exit_code(&e)
            ),
            Ok(_) => panic!("se esperaba Config y parseo ok"),
        }
    }

    #[test]
    fn cm_minimo_aplica_defaults() {
        let req = parse(r#"{"app_id":480,"output_dir":"/tmp/spacewar"}"#).unwrap();
        assert_eq!(req.app_id, Some(480));
        assert_eq!(req.depot_id, None);
        assert_eq!(req.branch, "public");
        assert_eq!(req.manifest_id, None);
        assert_eq!(req.output_dir, "/tmp/spacewar");
        assert_eq!(req.max_concurrent, crate::engine::DEFAULT_MAX_CONCURRENT);
        assert!(!req.validate);
        assert!(req.delta);
        assert!(req.delete_obsolete);
        assert!(req.record_installed);
        assert!(req.branch_password.is_none());
        assert!(req.depot_key_override.is_none());
        assert!(req.cdn_base_override.is_none());
        assert!(req.previous_manifest_file.is_none());
    }

    #[test]
    fn cm_completo_con_overrides_y_secretos() {
        let hex = "ab".repeat(32);
        let json = format!(
            r#"{{"app_id":480,"depot_id":481,"branch":"beta","manifest_id":123456789,
                "output_dir":"destino","max_concurrent":4,"validate":true,"delta":false,
                "delete_obsolete":false,"record_installed":false,
                "branch_password":"secreto-de-test","depot_key_hex":"{hex}",
                "cdn_base":"http://127.0.0.1:8080",
                "previous_manifest_file":"prev.manifest"}}"#
        );
        let req = parse(&json).unwrap();
        assert_eq!(req.depot_id, Some(481));
        assert_eq!(req.branch, "beta");
        assert_eq!(req.manifest_id, Some(123456789));
        assert_eq!(req.max_concurrent, 4);
        assert!(req.validate);
        assert!(!req.delta);
        assert!(!req.delete_obsolete);
        assert!(!req.record_installed);
        // Presencia sin imprimir el valor.
        assert!(req.branch_password.is_some());
        assert_eq!(req.depot_key_override, Some([0xab; 32]));
        assert_eq!(
            req.cdn_base_override.as_deref(),
            Some("http://127.0.0.1:8080")
        );
        assert_eq!(req.previous_manifest_file.as_deref(), Some("prev.manifest"));
    }

    #[test]
    fn cm_null_equivale_a_omitido() {
        let req = parse(
            r#"{"app_id":480,"depot_id":null,"branch":null,"manifest_id":null,
                "output_dir":"d","max_concurrent":null,"validate":null,
                "branch_password":null,"depot_key_hex":null,"cdn_base":null}"#,
        )
        .unwrap();
        assert_eq!(req.depot_id, None);
        assert_eq!(req.branch, "public");
        assert!(req.branch_password.is_none());
        // Password vacia tambien cuenta como sin password.
        let req = parse(r#"{"app_id":480,"output_dir":"d","branch_password":""}"#).unwrap();
        assert!(req.branch_password.is_none());
    }

    #[test]
    fn cm_rechaza_ids_y_tipos_invalidos() {
        for json in [
            r#"{"output_dir":"d"}"#,                     // sin app_id
            r#"{"app_id":0,"output_dir":"d"}"#,          // app_id 0
            r#"{"app_id":"480","output_dir":"d"}"#,      // app_id string
            r#"{"app_id":480.5,"output_dir":"d"}"#,      // app_id float
            r#"{"app_id":-1,"output_dir":"d"}"#,         // app_id negativo
            r#"{"app_id":4294967296,"output_dir":"d"}"#, // app_id > u32
            r#"{"app_id":480}"#,                         // sin output_dir
            r#"{"app_id":480,"output_dir":""}"#,         // output_dir vacio
            r#"{"app_id":480,"output_dir":3}"#,          // output_dir numero
            r#"{"app_id":480,"output_dir":"d","depot_id":0}"#,
            r#"{"app_id":480,"output_dir":"d","manifest_id":0}"#,
            r#"{"app_id":480,"output_dir":"d","branch":""}"#,
            r#"{"app_id":480,"output_dir":"d","branch":7}"#,
            r#"{"app_id":480,"output_dir":"d","max_concurrent":0}"#,
            r#"{"app_id":480,"output_dir":"d","max_concurrent":"8"}"#,
            r#"{"app_id":480,"output_dir":"d","validate":"si"}"#,
            r#"{"app_id":480,"output_dir":"d","delta":1}"#,
        ] {
            expect_config(json);
        }
    }

    #[test]
    fn cm_errores_no_filtran_secretos() {
        // branch_password de tipo invalido: el error no lleva el valor.
        let msg = expect_config(r#"{"app_id":480,"output_dir":"d","branch_password":987654321}"#);
        assert!(!msg.contains("987654321"), "error filtro el valor: {msg}");
        // depot_key_hex invalida: idem.
        let bad_key = "zz".repeat(32);
        let msg = expect_config(&format!(
            r#"{{"app_id":480,"output_dir":"d","depot_key_hex":"{bad_key}"}}"#
        ));
        assert!(!msg.contains(&bad_key), "error filtro la key: {msg}");
        // cdn_base con esquema invalido y posible token en la URL: idem.
        let msg = expect_config(
            r#"{"app_id":480,"output_dir":"d","cdn_base":"ftp://host/?token=secreto"}"#,
        );
        assert!(!msg.contains("secreto"), "error filtro la base: {msg}");
    }

    #[test]
    fn cm_cuenta_y_workshop_aceptados_password_json_rechazada() {
        // Cuenta + branch: username/remember/no_mobile/login_id opcionales.
        let req = parse(
            r#"{"app_id":480,"output_dir":"d","username":"cuenta",
                "remember_password":true,"no_mobile":true,"login_id":42,
                "branch":"beta"}"#,
        )
        .unwrap();
        assert_eq!(req.username.as_deref(), Some("cuenta"));
        assert!(req.remember_password && req.no_mobile);
        assert_eq!(req.login_id, Some(42));
        assert_eq!(req.branch, "beta");
        // Workshop sin app_id (sale del item) y con ugc + cuenta.
        let req = parse(r#"{"output_dir":"d","pubfile":123}"#).unwrap();
        assert_eq!(req.app_id, None);
        assert_eq!(req.pubfile, Some(123));
        let req = parse(r#"{"app_id":440,"output_dir":"d","ugc":456,"username":"cuenta"}"#).unwrap();
        assert_eq!(req.ugc, Some(456));
        // depot_keys_file ahora aplica al camino CM/Workshop.
        let req = parse(r#"{"app_id":480,"output_dir":"d","depot_keys_file":"k.txt"}"#).unwrap();
        assert_eq!(req.depot_keys_file.as_deref(), Some("k.txt"));
        // Password de cuenta por JSON: rechazada sin filtrar el valor.
        let msg = expect_config(
            r#"{"app_id":480,"output_dir":"d","username":"cuenta","password":"secreta"}"#,
        );
        assert!(!msg.contains("secreta"), "{msg}");
        assert!(msg.contains("DDM_PASSWORD"), "{msg}");
        // QR por FFI: valido sin username; con username, config.
        let req = parse(r#"{"app_id":480,"output_dir":"d","qr":true}"#).unwrap();
        assert!(req.qr);
        expect_config(r#"{"app_id":480,"output_dir":"d","qr":true,"username":"cuenta"}"#);
        // Combinaciones sin sentido: config, no silencio.
        for json in [
            r#"{"output_dir":"d","pubfile":123,"branch":"beta"}"#,
            r#"{"output_dir":"d","pubfile":123,"branch_password":"x"}"#,
            r#"{"output_dir":"d","ugc":456,"manifest_id":7}"#,
            r#"{"app_id":480,"output_dir":"d","username":"con espacio"}"#,
            r#"{"app_id":480,"output_dir":"d","username":""}"#,
            r#"{"app_id":480,"output_dir":"d","pubfile":0}"#,
            r#"{"app_id":480,"output_dir":"d","ugc":"456"}"#,
            r#"{"app_id":480,"output_dir":"d","login_id":0}"#,
        ] {
            expect_config(json);
        }
    }

    #[test]
    fn evento_resolved_sin_secretos() {
        let json = resolved_event_json(480, 481, "public", 123456789, 7);
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["event"], "resolved");
        assert_eq!(value["app_id"], 480);
        assert_eq!(value["depot_id"], 481);
        assert_eq!(value["branch"], "public");
        assert_eq!(value["gid"], 123456789);
        assert_eq!(value["cdn_bases"], 7);
        let keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(|k| k.as_str())
            .collect();
        assert_eq!(keys.len(), 6, "claves de mas en resolved: {keys:?}");
    }

    #[test]
    fn codigos_de_salida_incluyen_auth_5() {
        assert_eq!(exit_code(&crate::Error::Config("x".into())), 2);
        assert_eq!(exit_code(&crate::Error::Cancelled), 3);
        assert_eq!(exit_code(&crate::Error::NotImplemented("x".into())), 4);
        assert_eq!(exit_code(&crate::Error::Auth("x".into())), 5);
        assert_eq!(exit_code(&crate::Error::Network("x".into())), 1);
        assert_eq!(exit_code(&crate::Error::Io("x".into())), 1);
        assert_eq!(exit_code(&crate::Error::Manifest("x".into())), 1);
        assert_eq!(exit_code(&crate::Error::Chunk("x".into())), 1);
    }

    #[test]
    fn routing_sin_manifest_ni_app_es_config() {
        let cancel = CancelToken::new();
        let emit = |_: &str| {};
        for json in [r#"{"output_dir":"d"}"#, r#"[1,2]"#, r#""hola""#, "no-json"] {
            match run_json(json, &cancel, &emit) {
                Err(crate::Error::Config(_)) => {}
                Err(e) => panic!("{json}: se esperaba Config, codigo {}", exit_code(&e)),
                Ok(()) => panic!("{json}: corrio ok y no debia"),
            }
        }
    }

    #[test]
    fn cm_precancelado_cancela_sin_red_ni_disco() {
        let dir = std::env::temp_dir().join(format!("ddm-ffi-cm-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let json = format!(
            r#"{{"app_id":480,"depot_id":481,"output_dir":"{}"}}"#,
            dir.display()
        );
        let cancel = CancelToken::new();
        cancel.cancel();
        let events = Mutex::new(Vec::<String>::new());
        let emit = |event: &str| events.lock().unwrap().push(event.to_string());
        match run_json(&json, &cancel, &emit) {
            Err(crate::Error::Cancelled) => {}
            Err(e) => panic!("se esperaba Cancelled, codigo {}", exit_code(&e)),
            Ok(()) => panic!("corrio ok pese al token cancelado"),
        }
        assert!(events.lock().unwrap().is_empty());
        assert!(!dir.exists(), "no debia crear el destino");
    }

    #[cfg(not(feature = "cm"))]
    #[test]
    fn cm_sin_feature_es_not_implemented() {
        let cancel = CancelToken::new();
        let emit = |_: &str| {};
        match run_json(r#"{"app_id":480,"output_dir":"d"}"#, &cancel, &emit) {
            Err(crate::Error::NotImplemented(_)) => {}
            Err(e) => panic!("se esperaba NotImplemented, codigo {}", exit_code(&e)),
            Ok(()) => panic!("corrio ok sin feature cm"),
        }
    }
}
