//! Contrato CLI de autenticación sin red: QR (combos inválidos exit 2), modos
//! `-login-only`/`-logout`/`-auth-status` locales y rechazos de
//! secretos por argv sin filtrar el valor.

use std::path::PathBuf;
use std::process::{Command, Output};

fn run(args: &[&str], session_file: &PathBuf) -> Output {
    Command::new(env!("CARGO_BIN_EXE_DepotDownloaderMod"))
        .args(args)
        .env("DDM_SESSION_FILE", session_file)
        .env_remove("DDM_SIDECAR")
        .env_remove("DDM_PASSWORD")
        .env_remove("DDM_PASSWORD_FILE")
        .env_remove("DDM_BRANCH_PASSWORD")
        .env_remove("DDM_BRANCH_PASSWORD_FILE")
        .output()
        .expect("ejecutar el binario")
}

fn temp_session(tag: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "ddm-cli-auth-{}-{}",
        std::process::id(),
        tag
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    (dir.join("session.json"), dir)
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn qr_combos_invalidos_exit_2_sin_red() {
    let (session, dir) = temp_session("qr");
    for args in [
        vec!["-qr"],
        vec!["-login-only", "-username", "cuenta", "-qr"],
        vec!["-logout", "-qr"],
        vec!["-app", "480", "-username", "cuenta", "-qr"],
        vec!["-app", "480", "-manifestfile", "x.manifest", "-qr"],
    ] {
        let out = run(&args, &session);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", stderr(&out));
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn login_only_sin_username_y_combos_invalidos_exit_2() {
    let (session, dir) = temp_session("combos");
    for args in [
        vec!["-login-only"],
        vec!["-login-only", "-username", "cuenta", "-app", "480"],
        vec!["-logout", "-auth-status"],
        vec!["-logout", "-pubfile", "123"],
    ] {
        let out = run(&args, &session);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", stderr(&out));
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn betapassword_argv_rechazada_sin_filtrar() {
    let (session, dir) = temp_session("betapw");
    for flag in ["-betapassword", "-branchpassword", "-password"] {
        let out = run(&["-app", "480", flag, "secreta-de-test"], &session);
        assert_eq!(out.status.code(), Some(2), "{flag}");
        assert!(!stderr(&out).contains("secreta-de-test"), "{flag}");
        assert!(!stdout(&out).contains("secreta-de-test"), "{flag}");
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn auth_status_y_logout_locales_sin_filtrar_secretos() {
    let (session, dir) = temp_session("status-logout");
    // Sin archivo: status y logout idempotentes, exit 0.
    let out = run(&["-auth-status"], &session);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(stdout(&out).contains("Sin sesiones guardadas"));
    let out = run(&["-logout", "-username", "cuenta"], &session);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));

    // Sesión sembrada con valores falsos: status muestra presencia,
    // nunca los valores; logout borra el archivo entero.
    std::fs::write(
        &session,
        r#"{"version":1,"accounts":{"cuenta":{"refresh_token":"token-falso","guard_data":"guard-falso","machine_id":"abcd","steam_id":12345}}}"#,
    )
    .unwrap();
    let out = run(&["-auth-status", "--json-progress"], &session);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("\"has_refresh_token\":true"), "{text}");
    assert!(text.contains("\"has_guard_data\":true"), "{text}");
    assert!(text.contains("\"steam_id\":12345"), "{text}");
    assert!(!text.contains("token-falso") && !text.contains("guard-falso"), "{text}");

    let out = run(&["-logout", "-username", "cuenta"], &session);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(!session.exists(), "logout de la ultima cuenta borra el archivo");

    let out = run(&["-auth-status", "-username", "cuenta"], &session);
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("Sin sesion guardada para cuenta"));
    std::fs::remove_dir_all(&dir).ok();
}
