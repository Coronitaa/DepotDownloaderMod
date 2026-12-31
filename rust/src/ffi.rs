//! FFI C embebible. Contrato en `include/depotdownloader_mod.h`.
//! Todo puntero que entra se valida; ningun panic cruza la frontera
//! (catch_unwind) y los secretos viajan dentro del JSON de request en
//! memoria del proceso anfitrion, nunca por argv.

use crate::engine::{CancelToken, DownloadRequest, ProgressEvent};
use crate::manifest::{parse_depotkeys, parse_hex_key, parse_manifest};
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

/// # Safety: `token` debe venir de `ddm_cancel_token_new` y seguir vivo.
#[no_mangle]
pub unsafe extern "C" fn ddm_cancel_token_cancel(token: *mut c_void) {
    if !token.is_null() {
        (*(token as *const CancelToken)).cancel();
    }
}

/// # Safety: `token` debe venir de `ddm_cancel_token_new`; no usar despues.
#[no_mangle]
pub unsafe extern "C" fn ddm_cancel_token_free(token: *mut c_void) {
    if !token.is_null() {
        drop(Box::from_raw(token as *mut CancelToken));
    }
}

fn run_json(
    request_json: &str,
    cancel: &CancelToken,
    emit: &(dyn Fn(&str) + Send + Sync),
) -> Result<(), crate::Error> {
    let req: serde_json::Value = serde_json::from_str(request_json)
        .map_err(|e| crate::Error::Config(format!("request JSON invalida: {e}")))?;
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
        for file in &mut manifest.files {
            file.filename = crate::chunk::decrypt_filename(&file.filename, &key)?;
            if let Some(target) = &file.linktarget {
                file.linktarget = Some(crate::chunk::decrypt_filename(target, &key)?);
            }
        }
        manifest.filenames_encrypted = false;
    }
    // branch_password en proceso (no argv): el FFI todavia no resuelve
    // por CM, asi que aceptarla en silencio seria fingir. Error honesto.
    if req.get("branch_password").is_some() {
        return Err(crate::Error::NotImplemented(
            "branch_password por FFI requiere resolucion CM, todavia no expuesta en FFI".into(),
        ));
    }
    let delta = req.get("delta").and_then(|v| v.as_bool()).unwrap_or(true);
    let output_path = PathBuf::from(&output_dir);
    let previous = if !delta {
        None
    } else if let Some(path) = get_str("previous_manifest_file") {
        Some(crate::delta::load_previous_manifest_file(
            std::path::Path::new(&path),
        )?)
    } else {
        crate::delta::load_installed_manifest(&output_path, manifest.depot_id)
    };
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
    let report = crate::engine::download(&request, cancel, &|event| {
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

/// Ejecuta una descarga desde un JSON de request. Bloqueante.
/// Devuelve 0 ok, 1 error, 2 config, 3 cancelado, 4 no implementado.
/// El ultimo error queda en `ddm_last_error` (thread-local).
///
/// # Safety: `request_json` debe ser C string UTF-8 valido; `token` puede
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
        Ok(Err(crate::Error::Config(m))) => {
            set_last_error(&m);
            2
        }
        Ok(Err(crate::Error::NotImplemented(m))) => {
            set_last_error(&m);
            4
        }
        Ok(Err(e)) => {
            set_last_error(&e.to_string());
            1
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
