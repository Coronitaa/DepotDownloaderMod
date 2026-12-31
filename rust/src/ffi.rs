//! FFI C embebible. Contrato en `include/depotdownloader_mod.h`.
//! Todo puntero que entra se valida; ningun panic cruza la frontera
//! (catch_unwind) y los secretos viajan dentro del JSON de request en
//! memoria del proceso anfitrion, nunca por argv.
//!
//! Dos formas de request para `ddm_download_json`:
//! - Con `manifest_file`: camino historico (manifest local + `cdn_base`
//!   obligatoria). `branch_password` se rechaza: sin resolucion CM no
//!   hay donde usarla y aceptarla en silencio seria fingir.
//! - Sin `manifest_file` y con `app_id`: resolucion CM anonima
//!   (feature `cm`, default ON) y descarga con el mismo motor. Antes
//!   del evento `started` se emite `resolved` sin secretos. Sin la
//!   feature `cm` este camino sale `NotImplemented` (codigo 4).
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
    app_id: u32,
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
    // Caminos que el FFI no expone: error honesto, nunca ignorarlos en
    // silencio y bajar anonimo como si nada.
    for key in ["username", "password", "pubfile", "ugc"] {
        if present(req, key).is_some() {
            return Err(crate::Error::NotImplemented(format!(
                "request: {key} no esta expuesto por FFI (solo resolucion CM anonima de depot)"
            )));
        }
    }
    if present(req, "depot_keys_file").is_some() {
        return Err(config_err(
            "request: depot_keys_file no aplica al camino CM; usar depot_key_hex".into(),
        ));
    }
    let app_id = opt_positive_u32(req, "app_id")?
        .ok_or_else(|| config_err("request sin app_id (ni manifest_file)".into()))?;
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
    let max_concurrent = match opt_positive_u64(req, "max_concurrent")? {
        None => crate::engine::DEFAULT_MAX_CONCURRENT,
        Some(n) => usize::try_from(n)
            .map_err(|_| config_err("request: max_concurrent fuera de rango".into()))?,
    };
    // Password vacia = sin password (mismo criterio que BranchPassword).
    let branch_password = opt_string(req, "branch_password")?.filter(|s| !s.is_empty());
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
    // branch_password en proceso (no argv): con manifest local no hay
    // resolucion CM donde usarla, asi que aceptarla en silencio seria
    // fingir. Error honesto; el camino CM la acepta via JSON.
    if present(req, "branch_password").is_some() {
        return Err(crate::Error::NotImplemented(
            "branch_password por FFI requiere resolucion CM (request sin manifest_file, con app_id)".into(),
        ));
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

/// Camino CM anonimo: resuelve (cancelable con el mismo token), emite
/// `resolved` y baja con el motor comun, igual que cablea el CLI.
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
            "resolucion CM anonima por FFI requiere la feature cm (default); \
             este build es --no-default-features: usar manifest_file + cdn_base"
                .into(),
        ))
    }
    #[cfg(feature = "cm")]
    {
        // Password solo del JSON en proceso: sin prompt TTY (el host
        // manda) y sin leer el entorno del proceso anfitrion.
        let password = req
            .branch_password
            .take()
            .and_then(crate::cm::BranchPassword::new);
        let resolved = crate::cm::resolve(
            req.app_id,
            req.depot_id,
            &req.branch,
            req.manifest_id,
            &crate::cm::AuthOptions::default(),
            password,
            false,
            cancel,
        )?;
        if cancel.is_cancelled() {
            return Err(crate::Error::Cancelled);
        }
        let depot_key = req.depot_key_override.or(resolved.depot_key);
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
        let (cdn_base, cdn_bases, cdn_auth_token, effective_bases) =
            match req.cdn_base_override.take() {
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
    } else if present(&req, "app_id").is_some() {
        run_cm_json(parse_cm_request(&req)?, cancel, emit)
    } else {
        Err(crate::Error::Config(
            "request sin manifest_file ni app_id: manifest local (manifest_file + cdn_base) \
             o resolucion CM anonima (app_id + output_dir)"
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
        assert_eq!(req.app_id, 480);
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
    fn cm_rechaza_caminos_no_expuestos() {
        for key in ["username", "password", "pubfile", "ugc"] {
            let json = format!(r#"{{"app_id":480,"output_dir":"d","{key}":"x"}}"#);
            match parse(&json) {
                Err(crate::Error::NotImplemented(_)) => {}
                Err(e) => panic!(
                    "{key}: se esperaba NotImplemented, codigo {}",
                    exit_code(&e)
                ),
                Ok(_) => panic!("{key}: parseo ok y no debia"),
            }
        }
        expect_config(r#"{"app_id":480,"output_dir":"d","depot_keys_file":"k.txt"}"#);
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
