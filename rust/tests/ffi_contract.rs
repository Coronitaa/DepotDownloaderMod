//! Contrato FFI C sin red: codigos de salida del camino CM (anonimo,
//! con cuenta y Workshop: validacion, routing, cancelacion previa) y
//! del camino historico. La resolucion CM en vivo se prueba con
//! harness manual, no aca.

use depotdownloader_mod::ffi::{
    ddm_cancel_token_cancel, ddm_cancel_token_free, ddm_cancel_token_new, ddm_download_json,
    ddm_last_error, ddm_version,
};
use std::ffi::{c_char, c_void, CStr, CString};

extern "C" fn collect(event_json: *const c_char, user_data: *mut c_void) {
    // SAFETY: user_data es el &mut Vec<String> que pasa el test y el
    // evento es un C string valido durante la llamada.
    unsafe {
        let events = &mut *(user_data as *mut Vec<String>);
        events.push(CStr::from_ptr(event_json).to_string_lossy().into_owned());
    }
}

fn run(request_json: &str, token: *mut c_void) -> (i32, Vec<String>, String) {
    let request = CString::new(request_json).unwrap();
    let mut events: Vec<String> = Vec::new();
    // SAFETY: request vivo durante la llamada; token NULL o de
    // ddm_cancel_token_new; user_data apunta a `events`.
    let code = unsafe {
        ddm_download_json(
            request.as_ptr(),
            token,
            Some(collect),
            &mut events as *mut Vec<String> as *mut c_void,
        )
    };
    // SAFETY: puntero thread-local valido hasta la proxima llamada FFI.
    let last_error = unsafe { CStr::from_ptr(ddm_last_error()) }
        .to_string_lossy()
        .into_owned();
    (code, events, last_error)
}

#[test]
fn version_no_nula() {
    // SAFETY: C string estatico.
    let version = unsafe { CStr::from_ptr(ddm_version()) }
        .to_string_lossy()
        .into_owned();
    assert!(!version.is_empty());
}

#[test]
fn cm_invalido_es_config_2() {
    for json in [
        r#"{"app_id":0,"output_dir":"d"}"#,
        r#"{"app_id":480}"#,
        r#"{"output_dir":"d"}"#,
        r#"{"app_id":480,"output_dir":"d","depot_key_hex":"no-es-hex"}"#,
    ] {
        let (code, events, last_error) = run(json, std::ptr::null_mut());
        assert_eq!(code, 2, "request {json}");
        assert!(events.is_empty(), "request {json} emitio {events:?}");
        assert!(!last_error.is_empty(), "request {json} sin last_error");
    }
}

#[test]
fn cm_password_json_y_qr_combos_rechazados_sin_red() {
    // Password de cuenta por JSON: config 2, sin filtrar el valor.
    let (code, events, last_error) = run(
        r#"{"app_id":480,"output_dir":"d","username":"alguien","password":"secreta"}"#,
        std::ptr::null_mut(),
    );
    assert_eq!(code, 2);
    assert!(events.is_empty());
    assert!(!last_error.contains("secreta"), "{last_error}");
    // QR + username: config 2 (la cuenta sale del escaneo).
    let (code, events, _) = run(
        r#"{"app_id":480,"output_dir":"d","qr":true,"username":"alguien"}"#,
        std::ptr::null_mut(),
    );
    assert_eq!(code, 2);
    assert!(events.is_empty());
    // QR con manifest local: no hay CM donde usarlo, 4.
    let (code, events, _) = run(
        r#"{"manifest_file":"x.manifest","cdn_base":"http://127.0.0.1","output_dir":"d","qr":true}"#,
        std::ptr::null_mut(),
    );
    assert_eq!(code, 4);
    assert!(events.is_empty());
    // Cuenta/Workshop con manifest local: no hay CM donde usarlos, 4.
    let (code, events, _) = run(
        r#"{"manifest_file":"x.manifest","cdn_base":"http://127.0.0.1","output_dir":"d","pubfile":123}"#,
        std::ptr::null_mut(),
    );
    assert_eq!(code, 4);
    assert!(events.is_empty());
}

#[test]
fn cm_cuenta_y_workshop_precancelados_es_3_sin_red() {
    // Username/pubfile/ugc ya son caminos FFI validos: con el token
    // precancelado salen 3 sin tocar red ni disco (la resolucion en
    // vivo se prueba con harness manual).
    for json in [
        r#"{"app_id":480,"output_dir":"d","username":"alguien","branch":"beta"}"#,
        r#"{"output_dir":"d","pubfile":123}"#,
        r#"{"app_id":440,"output_dir":"d","ugc":456,"username":"alguien"}"#,
        r#"{"app_id":480,"output_dir":"d","qr":true}"#,
    ] {
        // SAFETY: token creado, cancelado y liberado por la API FFI.
        let token = ddm_cancel_token_new();
        unsafe { ddm_cancel_token_cancel(token) };
        let (code, events, _) = run(json, token);
        unsafe { ddm_cancel_token_free(token) };
        assert_eq!(code, 3, "request {json}");
        assert!(events.is_empty(), "request {json}");
    }
}

#[test]
fn cm_precancelado_es_3_sin_eventos() {
    let dir = std::env::temp_dir().join(format!("ddm-ffi-contract-cancel-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let json = format!(
        r#"{{"app_id":480,"depot_id":481,"output_dir":"{}"}}"#,
        dir.display()
    );
    // SAFETY: token creado, cancelado y liberado por la API FFI.
    let token = ddm_cancel_token_new();
    unsafe { ddm_cancel_token_cancel(token) };
    let (code, events, _) = run(&json, token);
    unsafe { ddm_cancel_token_free(token) };
    assert_eq!(code, 3);
    assert!(events.is_empty());
    assert!(!dir.exists(), "no debia crear el destino");
}

#[test]
fn request_nula_es_config_2() {
    // SAFETY: NULL es entrada valida segun el contrato (error 2).
    let code = unsafe {
        ddm_download_json(
            std::ptr::null(),
            std::ptr::null_mut(),
            None,
            std::ptr::null_mut(),
        )
    };
    assert_eq!(code, 2);
}
