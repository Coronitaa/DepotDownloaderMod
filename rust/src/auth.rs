//! Autenticación con cuenta Steam (vía C): almacén de sesión propio,
//! fuentes de contraseña/código Guard y handler de confirmación propio
//! sobre `aurelia-steam-vent` (feature `cm`).
//!
//! Reglas de secretos (sin excepciones):
//! - La contraseña nunca va por argv ni se loguea; llega por
//!   `DDM_PASSWORD`, por archivo `DDM_PASSWORD_FILE` (se avisa si en Unix
//!   no es 0600) o por prompt sin eco en la terminal (`/dev/tty` en Unix,
//!   `CONIN$` en Windows). Se zeroiza al dropear.
//! - El código Steam Guard llega por `DDM_GUARD_CODE` (un solo uso) o por
//!   prompt en `/dev/tty`; nunca se loguea. Tope: 3 intentos.
//! - Refresh token y guard_data viven solo en el almacén de sesión
//!   (JSON, escritura atómica, 0600 en Unix), nunca en argv/logs/JSON de
//!   progreso. El refresh token solo se persiste con `-remember-password`;
//!   el guard_data (machine token) se persiste siempre que Steam lo da.
//! - En modo sidecar (`DDM_SIDECAR=1`) stdin es el canal de cancelación:
//!   no hay prompts. Sin token guardado ni contraseña por entorno/archivo
//!   el login falla con error claro pidiendo login previo por CLI.
//!
//! Ruta del almacén: `DDM_SESSION_FILE` si está definida; si no,
//! `$XDG_DATA_HOME/depotdownloader-mod/session.json` o
//! `~/.local/share/depotdownloader-mod/session.json` en Unix, y
//! `%APPDATA%\DepotDownloaderMod\session.json` en Windows. En Windows no
//! se ajusta ACL: queda la del perfil de usuario (igual que
//! DepotDownloader con su token); el token va en claro protegido solo
//! por permisos de archivo. Documentado también en el README.
//!
//! Prompt sin eco: implementación mínima propia (termios vía `libc` en
//! Unix, `SetConsoleMode` en Windows) en vez de sumar `rpassword`
//! (MIT/Apache-2.0, válido pero no estaba en el árbol auditado; `libc`
//! ya es dependencia transitiva y es MIT OR Apache-2.0).

use crate::Error;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::PathBuf;

pub const MAX_GUARD_ATTEMPTS: u32 = 3;

/// Contraseña en memoria: no se imprime (Debug redactado) y se zeroiza
/// al dropear. No es protección contra un volcado del proceso, solo
/// higiene para que no quede en heap reutilizable ni en logs.
pub struct Password(String);

impl Password {
    pub fn new(raw: String) -> Self {
        Password(raw)
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for Password {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Password(<redactada>)")
    }
}

impl Drop for Password {
    fn drop(&mut self) {
        // SAFETY: sobrescribir los bytes con ceros mantiene UTF-8 válido.
        unsafe {
            for b in self.0.as_bytes_mut() {
                *b = 0;
            }
        }
    }
}

/// Sesión persistida por cuenta. `refresh_token`/`guard_data` son
/// secretos: este struct no deriva Debug a propósito.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct AccountSession {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_data: Option<String>,
    /// Identificador estable de máquina (hex aleatorio generado una vez
    /// por cuenta). Alimenta `MachineId::new` para que Steam vea siempre
    /// la misma máquina; sin esto el guard_data pierde sentido.
    #[serde(default)]
    pub machine_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steam_id: Option<u64>,
}

#[derive(Default, Serialize, Deserialize)]
struct SessionFile {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    accounts: BTreeMap<String, AccountSession>,
}

fn default_version() -> u32 {
    1
}

/// Almacén de sesión propio: un JSON por instalación, por cuenta.
#[derive(Clone, Debug)]
pub struct SessionStore {
    path: PathBuf,
}

impl SessionStore {
    pub fn new(path: PathBuf) -> Self {
        SessionStore { path }
    }

    pub fn from_env_or_default() -> Self {
        SessionStore::new(default_session_path())
    }

    pub fn path(&self) -> &PathBuf {
        &self.path
    }

    fn load_file(&self) -> Result<SessionFile, Error> {
        match std::fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| {
                Error::Auth(format!(
                    "el almacén de sesión {} está corrupto (JSON inválido); \
                     borralo para volver a iniciar sesión",
                    self.path.display()
                ))
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(SessionFile {
                version: 1,
                accounts: BTreeMap::new(),
            }),
            Err(e) => Err(Error::Io(format!(
                "leer almacén de sesión {}: {e}",
                self.path.display()
            ))),
        }
    }

    /// Escritura atómica: temporal en el mismo directorio (0600 en Unix
    /// desde la creación, nunca ventana con permisos laxos), fsync,
    /// rename sobre el destino, fsync del directorio.
    fn save_file(&self, file: &SessionFile) -> Result<(), Error> {
        let parent = self
            .path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        std::fs::create_dir_all(&parent).map_err(|e| {
            Error::Io(format!(
                "crear directorio de sesión {}: {e}",
                parent.display()
            ))
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700));
        }
        let body = serde_json::to_vec_pretty(file)
            .map_err(|e| Error::Io(format!("serializar sesión: {e}")))?;
        let tmp = parent.join(format!(
            ".session.json.tmp-{}-{}",
            std::process::id(),
            random_hex(6)
        ));
        let write_tmp = || -> std::io::Result<()> {
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts.open(&tmp)?;
            f.write_all(&body)?;
            f.sync_all()?;
            Ok(())
        };
        if let Err(e) = write_tmp() {
            let _ = std::fs::remove_file(&tmp);
            return Err(Error::Io(format!(
                "escribir almacén de sesión {}: {e}",
                self.path.display()
            )));
        }
        std::fs::rename(&tmp, &self.path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            Error::Io(format!(
                "renombrar almacén de sesión {}: {e}",
                self.path.display()
            ))
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600));
            if let Ok(dir) = std::fs::File::open(&parent) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    }

    fn update<F: FnOnce(&mut AccountSession)>(
        &self,
        account: &str,
        f: F,
    ) -> Result<AccountSession, Error> {
        let mut file = self.load_file()?;
        let entry = file.accounts.entry(account.to_string()).or_default();
        f(entry);
        let snapshot = entry.clone();
        self.save_file(&file)?;
        Ok(snapshot)
    }

    pub fn get(&self, account: &str) -> Result<Option<AccountSession>, Error> {
        Ok(self.load_file()?.accounts.get(account).cloned())
    }

    /// Machine id estable por cuenta: se genera y persiste la primera
    /// vez; después siempre el mismo.
    pub fn ensure_machine_id(&self, account: &str) -> Result<String, Error> {
        if let Some(s) = self.get(account)? {
            if !s.machine_id.is_empty() {
                return Ok(s.machine_id);
            }
        }
        let id = random_hex(16);
        let saved = self.update(account, |s| {
            if s.machine_id.is_empty() {
                s.machine_id = id.clone();
            }
        })?;
        Ok(saved.machine_id)
    }

    pub fn guard_data(&self, account: &str) -> Result<Option<String>, Error> {
        Ok(self.get(account)?.and_then(|s| s.guard_data))
    }

    pub fn set_guard_data(&self, account: &str, guard_data: String) -> Result<(), Error> {
        self.update(account, |s| s.guard_data = Some(guard_data))?;
        Ok(())
    }

    pub fn refresh_token(&self, account: &str) -> Result<Option<String>, Error> {
        Ok(self.get(account)?.and_then(|s| s.refresh_token))
    }

    /// Persiste (o borra, con `None`) el refresh token. Solo se llama
    /// con token cuando el usuario pidió `-remember-password`, o con
    /// `None` cuando Steam lo rechazó/expiró.
    pub fn set_refresh_token(
        &self,
        account: &str,
        token: Option<String>,
        steam_id: Option<u64>,
    ) -> Result<(), Error> {
        self.update(account, |s| {
            s.refresh_token = token;
            if steam_id.is_some() {
                s.steam_id = steam_id;
            }
        })?;
        Ok(())
    }

    /// Estado local de una cuenta (sin red, sin valores secretos):
    /// solo presencia de refresh token / guard_data y steam_id.
    pub fn status(&self, account: &str) -> Result<Option<AccountStatus>, Error> {
        Ok(self
            .load_file()?
            .accounts
            .get(account)
            .map(|s| AccountStatus::from_session(account, s)))
    }

    /// Estado local de todas las cuentas guardadas, ordenadas por nombre.
    pub fn statuses(&self) -> Result<Vec<AccountStatus>, Error> {
        Ok(self
            .load_file()?
            .accounts
            .iter()
            .map(|(account, s)| AccountStatus::from_session(account, s))
            .collect())
    }

    /// Logout local de una cuenta: elimina su entrada completa (refresh
    /// token, guard_data, machine id y steam_id) reescribiendo el
    /// almacén atómicamente (0600 en Unix). Si no quedan cuentas, el
    /// archivo se sobrescribe con ceros, se sincroniza y se borra.
    /// Es borrado lógico: en SSD/FS con journaling no garantiza wipe
    /// físico de los bloques viejos. Idempotente: cuenta ausente no es
    /// error. No revoca nada del lado de Steam (esta vía no lo ofrece).
    pub fn logout(&self, account: &str) -> Result<LogoutOutcome, Error> {
        let mut file = self.load_file()?;
        let Some(removed) = file.accounts.remove(account) else {
            return Ok(LogoutOutcome::default());
        };
        let outcome = LogoutOutcome {
            existed: true,
            had_refresh_token: removed.refresh_token.is_some(),
            had_guard_data: removed.guard_data.is_some(),
            accounts_removed: 1,
            file_removed: file.accounts.is_empty(),
        };
        self.persist_after_logout(&file)?;
        Ok(outcome)
    }

    /// Logout local de todas las cuentas guardadas. Mismas garantías y
    /// límites que `logout`.
    pub fn logout_all(&self) -> Result<LogoutOutcome, Error> {
        let file = self.load_file()?;
        if file.accounts.is_empty() {
            return Ok(LogoutOutcome::default());
        }
        let outcome = LogoutOutcome {
            existed: true,
            had_refresh_token: file.accounts.values().any(|s| s.refresh_token.is_some()),
            had_guard_data: file.accounts.values().any(|s| s.guard_data.is_some()),
            accounts_removed: file.accounts.len(),
            file_removed: true,
        };
        self.persist_after_logout(&SessionFile {
            version: file.version,
            accounts: BTreeMap::new(),
        })?;
        Ok(outcome)
    }

    fn persist_after_logout(&self, file: &SessionFile) -> Result<(), Error> {
        if file.accounts.is_empty() {
            // Sin cuentas: sobrescribir con ceros + fsync + unlink, en
            // vez de dejar un JSON vacío con la ruta de siempre.
            match std::fs::metadata(&self.path) {
                Ok(meta) => {
                    let len = meta.len() as usize;
                    let wipe = || -> std::io::Result<()> {
                        let mut f = std::fs::OpenOptions::new().write(true).open(&self.path)?;
                        f.write_all(&vec![0u8; len])?;
                        f.sync_all()
                    };
                    if let Err(e) = wipe() {
                        return Err(Error::Io(format!(
                            "sobrescribir almacén de sesión {} antes de borrarlo: {e}",
                            self.path.display()
                        )));
                    }
                    std::fs::remove_file(&self.path).map_err(|e| {
                        Error::Io(format!(
                            "borrar almacén de sesión {}: {e}",
                            self.path.display()
                        ))
                    })?;
                    #[cfg(unix)]
                    if let Some(parent) = self.path.parent() {
                        if let Ok(dir) = std::fs::File::open(parent) {
                            let _ = dir.sync_all();
                        }
                    }
                    Ok(())
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(Error::Io(format!(
                    "leer almacén de sesión {}: {e}",
                    self.path.display()
                ))),
            }
        } else {
            self.save_file(file)
        }
    }
}

/// Estado local de una cuenta para `-auth-status`: presencia de
/// secretos, nunca sus valores. No valida contra Steam (sin red): un
/// refresh token presente puede estar expirado o revocado.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountStatus {
    pub account: String,
    pub has_refresh_token: bool,
    pub has_guard_data: bool,
    pub steam_id: Option<u64>,
}

impl AccountStatus {
    fn from_session(account: &str, session: &AccountSession) -> Self {
        AccountStatus {
            account: account.to_string(),
            has_refresh_token: session.refresh_token.is_some(),
            has_guard_data: session.guard_data.is_some(),
            steam_id: session.steam_id,
        }
    }
}

/// Resultado de un logout local. Sin valores secretos.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LogoutOutcome {
    pub existed: bool,
    pub had_refresh_token: bool,
    pub had_guard_data: bool,
    pub accounts_removed: usize,
    pub file_removed: bool,
}

pub fn default_session_path() -> PathBuf {
    if let Ok(p) = std::env::var("DDM_SESSION_FILE") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            if !appdata.is_empty() {
                return PathBuf::from(appdata)
                    .join("DepotDownloaderMod")
                    .join("session.json");
            }
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
            if !xdg.is_empty() {
                return PathBuf::from(xdg)
                    .join("depotdownloader-mod")
                    .join("session.json");
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            if !home.is_empty() {
                return PathBuf::from(home)
                    .join(".local")
                    .join("share")
                    .join("depotdownloader-mod")
                    .join("session.json");
            }
        }
    }
    PathBuf::from(".depotdownloader-mod-session.json")
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_ok();
    if !filled {
        // Fallback (Windows / sin urandom): tiempo + pid + contador,
        // hasheado. Alcanza para un identificador estable, no es una clave.
        use sha1::Digest;
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut hasher = sha1::Sha1::new();
        hasher.update(now.to_le_bytes());
        hasher.update(std::process::id().to_le_bytes());
        hasher.update(n.to_le_bytes());
        let digest = hasher.finalize();
        for (i, b) in buf.iter_mut().enumerate() {
            *b = digest[i % digest.len()];
        }
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// Cómo se va a autenticar un `-username`: decisión pura, testeada sin
/// red ni terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthPlan {
    /// Refresh token guardado y vigente.
    RefreshToken,
    PasswordFromEnv,
    PasswordFromFile,
    PasswordPrompt,
    /// Sidecar sin token ni contraseña por entorno/archivo: no prompt.
    SidecarNeedsLogin,
    /// Sin terminal y sin otra fuente.
    NoPasswordSource,
}

pub fn choose_auth_plan(
    has_valid_token: bool,
    has_env_password: bool,
    has_password_file: bool,
    sidecar: bool,
    tty_available: bool,
) -> AuthPlan {
    if has_valid_token {
        AuthPlan::RefreshToken
    } else if has_env_password {
        AuthPlan::PasswordFromEnv
    } else if has_password_file {
        AuthPlan::PasswordFromFile
    } else if sidecar {
        AuthPlan::SidecarNeedsLogin
    } else if tty_available {
        AuthPlan::PasswordPrompt
    } else {
        AuthPlan::NoPasswordSource
    }
}

pub fn sidecar_mode() -> bool {
    std::env::var("DDM_SIDECAR")
        .map(|v| v == "1")
        .unwrap_or(false)
}

pub fn env_password_present() -> bool {
    std::env::var("DDM_PASSWORD")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
}

pub fn password_file_present() -> bool {
    std::env::var("DDM_PASSWORD_FILE")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
}

/// Lee un secreto de un archivo indicado por entorno (`label` es el
/// nombre de la variable, p. ej. `DDM_PASSWORD_FILE`): avisa si en Unix
/// no es 0600, recorta solo el salto de línea final y nunca loguea el
/// contenido. `auth_error` elige exit 5 (cuenta) o 2 (configuración).
pub(crate) fn read_secret_file(
    path: &str,
    label: &str,
    auth_error: bool,
) -> Result<String, Error> {
    let err = |m: String| {
        if auth_error {
            Error::Auth(m)
        } else {
            Error::Config(m)
        }
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(path) {
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                eprintln!(
                    "aviso: {label} ({path}) tiene permisos {mode:03o}; \
                     se recomienda 0600 porque contiene un secreto"
                );
            }
        }
    }
    let mut text =
        std::fs::read_to_string(path).map_err(|e| err(format!("leer {label} ({path}): {e}")))?;
    // Solo se recorta el salto de línea final del archivo.
    while text.ends_with('\n') || text.ends_with('\r') {
        text.pop();
    }
    if text.is_empty() {
        return Err(err(format!("{label} está vacío")));
    }
    Ok(text)
}

/// Lee la contraseña de `DDM_PASSWORD` o `DDM_PASSWORD_FILE`.
/// `Ok(None)` = ninguna de las dos fuentes está definida.
pub fn password_from_env_or_file() -> Result<Option<Password>, Error> {
    if let Ok(v) = std::env::var("DDM_PASSWORD") {
        if !v.is_empty() {
            return Ok(Some(Password::new(v)));
        }
    }
    if let Ok(path) = std::env::var("DDM_PASSWORD_FILE") {
        if !path.trim().is_empty() {
            return Ok(Some(Password::new(read_secret_file(
                &path,
                "DDM_PASSWORD_FILE",
                true,
            )?)));
        }
    }
    Ok(None)
}

/// ¿Hay terminal para prompt? En Unix, `/dev/tty` abrible; en Windows,
/// `CONIN$`. En sidecar nunca se pregunta (stdin es cancelación).
pub fn tty_available() -> bool {
    #[cfg(unix)]
    {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .is_ok()
    }
    #[cfg(windows)]
    {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("CONIN$")
            .is_ok()
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

/// Prompt sin eco en la terminal de control (nunca stdin: en sidecar
/// stdin es cancelación y en CLI puede venir redirigido).
pub fn prompt_password(account: &str) -> Result<Password, Error> {
    let line = read_line_no_echo(&format!("Contraseña de Steam para {account}: "))?;
    if line.is_empty() {
        return Err(Error::Auth("contraseña vacía; login cancelado".into()));
    }
    Ok(Password::new(line))
}

/// Prompt genérico sin eco en la terminal de control (`/dev/tty` +
/// termios en Unix, `CONIN$` + `SetConsoleMode` en Windows). Lo reusan
/// la contraseña de cuenta, el código Guard y la password de branch:
/// un solo mecanismo, nunca stdin ni argv.
#[cfg_attr(not(feature = "cm"), allow(dead_code))]
pub(crate) fn prompt_secret(prompt: &str) -> Result<String, Error> {
    read_line_no_echo(prompt)
}

/// Prompt de código Guard en la terminal de control. Vacío = abortar.
pub fn prompt_guard_code(prompt: &str) -> Result<Option<String>, Error> {
    let line = read_line_no_echo(prompt)?;
    let code = line.trim().to_string();
    if code.is_empty() {
        Ok(None)
    } else {
        Ok(Some(code))
    }
}

#[cfg(unix)]
fn read_line_no_echo(prompt: &str) -> Result<String, Error> {
    use std::os::unix::io::AsRawFd;
    let mut tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .map_err(|e| Error::Auth(format!("sin terminal para el prompt (/dev/tty): {e}")))?;
    write!(tty, "{prompt}").ok();
    tty.flush().ok();
    let fd = tty.as_raw_fd();
    // SAFETY: termios es POD; tcgetattr/tcsetattr sobre el fd de la tty
    // abierta. Se restaura siempre, también si la lectura falla.
    let original = unsafe {
        let mut term: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut term) != 0 {
            None
        } else {
            let mut no_echo = term;
            no_echo.c_lflag &= !libc::ECHO;
            libc::tcsetattr(fd, libc::TCSANOW, &no_echo);
            Some(term)
        }
    };
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    let read_result = loop {
        match tty.read(&mut byte) {
            Ok(0) => break Ok(()),
            Ok(_) if byte[0] == b'\n' || byte[0] == b'\r' => break Ok(()),
            Ok(_) => buf.push(byte[0]),
            Err(e) => break Err(e),
        }
    };
    if let Some(term) = original {
        unsafe {
            libc::tcsetattr(fd, libc::TCSANOW, &term);
        }
    }
    writeln!(tty).ok();
    read_result.map_err(|e| Error::Auth(format!("leer de la terminal: {e}")))?;
    String::from_utf8(buf).map_err(|_| Error::Auth("la entrada no es UTF-8 válido".into()))
}

#[cfg(windows)]
fn read_line_no_echo(prompt: &str) -> Result<String, Error> {
    // Implementación mínima con la API de consola de Windows, sin crate.
    #[allow(non_camel_case_types)]
    type HANDLE = *mut core::ffi::c_void;
    extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> HANDLE;
        fn GetConsoleMode(handle: HANDLE, mode: *mut u32) -> i32;
        fn SetConsoleMode(handle: HANDLE, mode: u32) -> i32;
    }
    const STD_INPUT_HANDLE: u32 = 0xFFFF_FFF6; // -10
    const ENABLE_ECHO_INPUT: u32 = 0x0004;
    let mut conin = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("CONIN$")
        .map_err(|e| Error::Auth(format!("sin consola para el prompt (CONIN$): {e}")))?;
    let mut conout = std::fs::OpenOptions::new()
        .write(true)
        .open("CONOUT$")
        .unwrap_or_else(|_| std::fs::File::create("NUL").expect("NUL"));
    write!(conout, "{prompt}").ok();
    conout.flush().ok();
    // SAFETY: handle de stdin de la consola; se restaura el modo siempre.
    let original = unsafe {
        let handle = GetStdHandle(STD_INPUT_HANDLE);
        let mut mode: u32 = 0;
        if !handle.is_null() && GetConsoleMode(handle, &mut mode) != 0 {
            SetConsoleMode(handle, mode & !ENABLE_ECHO_INPUT);
            Some((handle, mode))
        } else {
            None
        }
    };
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    let read_result = loop {
        match conin.read(&mut byte) {
            Ok(0) => break Ok(()),
            Ok(_) if byte[0] == b'\n' || byte[0] == b'\r' => break Ok(()),
            Ok(_) => buf.push(byte[0]),
            Err(e) => break Err(e),
        }
    };
    if let Some((handle, mode)) = original {
        unsafe {
            SetConsoleMode(handle, mode);
        }
    }
    writeln!(conout).ok();
    read_result.map_err(|e| Error::Auth(format!("leer de la consola: {e}")))?;
    // La consola puede entregar CRLF: el \r ya cortó la lectura.
    String::from_utf8(buf).map_err(|_| Error::Auth("la entrada no es UTF-8 válido".into()))
}

#[cfg(not(any(unix, windows)))]
fn read_line_no_echo(_prompt: &str) -> Result<String, Error> {
    Err(Error::Auth(
        "prompt sin eco no soportado en esta plataforma; usá DDM_PASSWORD o DDM_PASSWORD_FILE"
            .into(),
    ))
}

/// Clase de método de confirmación, espejo propio de la de aurelia para
/// poder testear la decisión sin construir tipos de la librería (no
/// tienen constructor público).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MethodClass {
    Code,
    Confirmation,
    Stored,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeKind {
    Email,
    Device,
}

#[derive(Clone, Debug)]
pub struct MethodInfo {
    pub class: MethodClass,
    pub code_kind: Option<CodeKind>,
    /// Tipo legible de aurelia ("email", "device code", …).
    pub kind_label: &'static str,
    /// Detalle del servidor (p. ej. email enmascarado). No es secreto.
    pub details: String,
}

/// Decisión pura del handler Guard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuardDecision {
    /// Esperar confirmación fuera de banda (app/email) o machine token:
    /// `ConfirmationAction::None` en aurelia. Ojo: devolver `None` del
    /// handler con métodos Stored daría UnsupportedConfirmationAction.
    WaitOutOfBand,
    /// Pedir código de este tipo.
    AskCode(CodeKind),
    /// Tope de intentos alcanzado.
    TooManyAttempts,
    /// Steam pide algo que no sabemos responder.
    Unsupported,
}

/// Preferencia: confirmación en la app salvo `-no-mobile`; si no hay
/// confirmación o está `-no-mobile`, código; machine token/none se
/// espera por polling. El tope de intentos solo aplica a códigos.
pub fn decide_guard(
    methods: &[MethodInfo],
    no_mobile: bool,
    code_attempts_used: u32,
) -> GuardDecision {
    let has_confirmation = methods.iter().any(|m| m.class == MethodClass::Confirmation);
    if has_confirmation && !no_mobile {
        return GuardDecision::WaitOutOfBand;
    }
    if let Some(m) = methods.iter().find(|m| m.class == MethodClass::Code) {
        if code_attempts_used >= MAX_GUARD_ATTEMPTS {
            return GuardDecision::TooManyAttempts;
        }
        return GuardDecision::AskCode(m.code_kind.unwrap_or(CodeKind::Device));
    }
    if has_confirmation {
        // -no-mobile pero Steam solo ofrece confirmación: esperar igual
        // es mejor que fallar; el deadline total acota la espera.
        return GuardDecision::WaitOutOfBand;
    }
    if methods
        .iter()
        .all(|m| matches!(m.class, MethodClass::Stored | MethodClass::None))
    {
        return GuardDecision::WaitOutOfBand;
    }
    GuardDecision::Unsupported
}

#[cfg(feature = "cm")]
mod vent_impl {
    use super::*;
    use steam_vent::auth::{
        AuthConfirmationHandler, ConfirmationAction, ConfirmationMethod, ConfirmationMethodClass,
        GuardDataStore, GuardTokenType, SteamGuardToken,
    };

    /// Error del almacén para el trait de aurelia. Sin valores secretos.
    #[derive(Debug)]
    pub struct SessionStoreError(String);

    impl std::fmt::Display for SessionStoreError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.0)
        }
    }
    impl std::error::Error for SessionStoreError {}

    impl From<Error> for SessionStoreError {
        fn from(e: Error) -> Self {
            SessionStoreError(e.to_string())
        }
    }

    /// `GuardDataStore` propio sobre el almacén de sesión: el machine
    /// token vive junto al refresh token, con la misma política 0600.
    pub struct SessionGuardStore {
        pub store: SessionStore,
    }

    impl GuardDataStore for SessionGuardStore {
        type Err = SessionStoreError;

        fn store(
            &mut self,
            account: &str,
            machine_token: String,
        ) -> impl std::future::Future<Output = Result<(), Self::Err>> + Send {
            let result = self
                .store
                .set_guard_data(account, machine_token)
                .map_err(SessionStoreError::from);
            std::future::ready(result)
        }

        fn load(
            &mut self,
            account: &str,
        ) -> impl std::future::Future<Output = Result<Option<String>, Self::Err>> + Send {
            let result = self
                .store
                .guard_data(account)
                .map_err(SessionStoreError::from);
            std::future::ready(result)
        }
    }

    /// Handler Steam Guard propio: español, tope de 3 códigos, código por
    /// `DDM_GUARD_CODE` (un uso) o prompt en `/dev/tty`, confirmación en
    /// app salvo `-no-mobile`. En sidecar no hay prompt: solo env o
    /// confirmación en app. Nunca loguea el código.
    pub struct SteamGuardHandler {
        pub no_mobile: bool,
        pub sidecar: bool,
        attempts: u32,
        env_code: Option<String>,
    }

    impl SteamGuardHandler {
        pub fn new(no_mobile: bool, sidecar: bool) -> Self {
            SteamGuardHandler {
                no_mobile,
                sidecar,
                attempts: 0,
                env_code: std::env::var("DDM_GUARD_CODE")
                    .ok()
                    .filter(|v| !v.trim().is_empty()),
            }
        }
    }

    impl AuthConfirmationHandler for SteamGuardHandler {
        fn handle_confirmation<'this>(
            &'this mut self,
            allowed_confirmations: &[ConfirmationMethod],
        ) -> Box<dyn std::future::Future<Output = Option<ConfirmationAction>> + Send + 'this>
        {
            let methods: Vec<MethodInfo> = allowed_confirmations
                .iter()
                .map(|m| MethodInfo {
                    class: match m.class() {
                        ConfirmationMethodClass::Code => MethodClass::Code,
                        ConfirmationMethodClass::Confirmation => MethodClass::Confirmation,
                        ConfirmationMethodClass::Stored => MethodClass::Stored,
                        ConfirmationMethodClass::None => MethodClass::None,
                    },
                    code_kind: m.token_type().map(|t| match t {
                        GuardTokenType::Email => CodeKind::Email,
                        GuardTokenType::Device => CodeKind::Device,
                    }),
                    kind_label: m.confirmation_type(),
                    details: m.confirmation_details().to_string(),
                })
                .collect();
            let decision = decide_guard(&methods, self.no_mobile, self.attempts);
            match decision {
                GuardDecision::WaitOutOfBand => {
                    let has_confirmation =
                        methods.iter().any(|m| m.class == MethodClass::Confirmation);
                    if has_confirmation {
                        eprintln!(
                            "Steam Guard: confirmá el inicio de sesión en la app de Steam \
                             (esperando…; Ctrl+C cancela)."
                        );
                    }
                    Box::new(async { Some(ConfirmationAction::None) })
                }
                GuardDecision::TooManyAttempts => {
                    eprintln!(
                        "Steam Guard: demasiados códigos incorrectos ({MAX_GUARD_ATTEMPTS}); \
                         login cancelado."
                    );
                    Box::new(async { Some(ConfirmationAction::Abort) })
                }
                GuardDecision::Unsupported => Box::new(async { None }),
                GuardDecision::AskCode(kind) => {
                    self.attempts += 1;
                    let attempt = self.attempts;
                    let details = methods
                        .iter()
                        .find(|m| m.class == MethodClass::Code)
                        .map(|m| m.details.clone())
                        .unwrap_or_default();
                    let token_type = match kind {
                        CodeKind::Email => GuardTokenType::Email,
                        CodeKind::Device => GuardTokenType::Device,
                    };
                    if let Some(code) = self.env_code.take() {
                        // Un solo uso: si Steam lo rechaza, el próximo
                        // intento pide prompt (o aborta en sidecar).
                        eprintln!("Steam Guard: usando el código de DDM_GUARD_CODE.");
                        return Box::new(async move {
                            Some(ConfirmationAction::GuardToken(
                                SteamGuardToken::new(code.trim().to_string()),
                                token_type,
                            ))
                        });
                    }
                    if self.sidecar {
                        eprintln!(
                            "Steam Guard: Steam pide un código y en modo sidecar no hay \
                             prompt; definí DDM_GUARD_CODE o iniciá sesión antes por CLI."
                        );
                        return Box::new(async { Some(ConfirmationAction::Abort) });
                    }
                    let prompt = match kind {
                        CodeKind::Email => {
                            if details.is_empty() {
                                format!(
                                    "Código Steam Guard enviado por email \
                                     (intento {attempt}/{MAX_GUARD_ATTEMPTS}, vacío cancela): "
                                )
                            } else {
                                format!(
                                    "Código Steam Guard enviado a {details} \
                                     (intento {attempt}/{MAX_GUARD_ATTEMPTS}, vacío cancela): "
                                )
                            }
                        }
                        CodeKind::Device => format!(
                            "Código Steam Guard de la app móvil \
                             (intento {attempt}/{MAX_GUARD_ATTEMPTS}, vacío cancela): "
                        ),
                    };
                    Box::new(async move {
                        // Prompt bloqueante fuera del runtime: el polling
                        // de tokens sigue en otro worker.
                        let read =
                            tokio::task::spawn_blocking(move || prompt_guard_code(&prompt)).await;
                        match read {
                            Ok(Ok(Some(code))) => Some(ConfirmationAction::GuardToken(
                                SteamGuardToken::new(code),
                                token_type,
                            )),
                            Ok(Ok(None)) => {
                                eprintln!("Steam Guard: código vacío; login cancelado.");
                                Some(ConfirmationAction::Abort)
                            }
                            _ => {
                                eprintln!(
                                    "Steam Guard: no se pudo leer el código de la terminal; \
                                     login cancelado."
                                );
                                Some(ConfirmationAction::Abort)
                            }
                        }
                    })
                }
            }
        }
    }
}

#[cfg(feature = "cm")]
pub use vent_impl::{SessionGuardStore, SessionStoreError, SteamGuardHandler};

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store(tag: &str) -> (SessionStore, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "ddm-auth-test-{}-{}-{}",
            std::process::id(),
            tag,
            random_hex(4)
        ));
        let path = dir.join("session.json");
        (SessionStore::new(path.clone()), dir)
    }

    #[test]
    fn almacen_roundtrip_y_machine_id_estable() {
        let (store, dir) = temp_store("roundtrip");
        assert!(store.get("cuenta").unwrap().is_none());
        let mid1 = store.ensure_machine_id("cuenta").unwrap();
        let mid2 = store.ensure_machine_id("cuenta").unwrap();
        assert_eq!(mid1, mid2);
        assert_eq!(mid1.len(), 32);
        store
            .set_guard_data("cuenta", "guard-secreto".into())
            .unwrap();
        store
            .set_refresh_token(
                "cuenta",
                Some("token-secreto".into()),
                Some(76561198000000000),
            )
            .unwrap();
        // Otra cuenta no pisa la primera.
        store.set_guard_data("otra", "guard-otra".into()).unwrap();
        assert_eq!(
            store.guard_data("cuenta").unwrap().as_deref(),
            Some("guard-secreto")
        );
        assert_eq!(
            store.refresh_token("cuenta").unwrap().as_deref(),
            Some("token-secreto")
        );
        assert_eq!(
            store.get("cuenta").unwrap().unwrap().steam_id,
            Some(76561198000000000)
        );
        assert_eq!(
            store.guard_data("otra").unwrap().as_deref(),
            Some("guard-otra")
        );
        assert!(store.refresh_token("otra").unwrap().is_none());
        // Borrar token conserva guard_data y machine_id.
        store.set_refresh_token("cuenta", None, None).unwrap();
        assert!(store.refresh_token("cuenta").unwrap().is_none());
        assert_eq!(
            store.guard_data("cuenta").unwrap().as_deref(),
            Some("guard-secreto")
        );
        assert_eq!(store.ensure_machine_id("cuenta").unwrap(), mid1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn almacen_0600_y_sin_temporales() {
        use std::os::unix::fs::PermissionsExt;
        let (store, dir) = temp_store("perms");
        store.set_guard_data("cuenta", "x".into()).unwrap();
        let mode = std::fs::metadata(store.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "modo {mode:03o}");
        let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "dir {dir_mode:03o}");
        // Atomicidad observable: no quedan temporales tras guardar.
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["session.json".to_string()]);
        // Re-guardar sobre un archivo con permisos laxos lo vuelve 0600.
        std::fs::set_permissions(store.path(), std::fs::Permissions::from_mode(0o644)).unwrap();
        store.set_guard_data("cuenta", "y".into()).unwrap();
        let mode = std::fs::metadata(store.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn almacen_corrupto_error_sin_contenido() {
        let (store, dir) = temp_store("corrupto");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(store.path(), b"{no es json token-secreto").unwrap();
        let err = match store.get("cuenta") {
            Ok(_) => panic!("debería fallar"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("corrupto"), "{err}");
        assert!(
            !err.contains("token-secreto"),
            "no filtrar contenido: {err}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn plan_seleccion_token_vs_password() {
        // Token vigente gana siempre, incluso en sidecar.
        assert_eq!(
            choose_auth_plan(true, true, true, true, false),
            AuthPlan::RefreshToken
        );
        assert_eq!(
            choose_auth_plan(true, false, false, false, true),
            AuthPlan::RefreshToken
        );
        // Sin token: env > archivo > prompt.
        assert_eq!(
            choose_auth_plan(false, true, true, false, true),
            AuthPlan::PasswordFromEnv
        );
        assert_eq!(
            choose_auth_plan(false, false, true, false, true),
            AuthPlan::PasswordFromFile
        );
        assert_eq!(
            choose_auth_plan(false, false, false, false, true),
            AuthPlan::PasswordPrompt
        );
        // Sidecar: env/archivo sí, prompt no.
        assert_eq!(
            choose_auth_plan(false, true, false, true, true),
            AuthPlan::PasswordFromEnv
        );
        assert_eq!(
            choose_auth_plan(false, false, true, true, false),
            AuthPlan::PasswordFromFile
        );
        assert_eq!(
            choose_auth_plan(false, false, false, true, true),
            AuthPlan::SidecarNeedsLogin
        );
        // Sin terminal ni fuentes: error claro, no cuelgue.
        assert_eq!(
            choose_auth_plan(false, false, false, false, false),
            AuthPlan::NoPasswordSource
        );
    }

    fn method(class: MethodClass, kind: Option<CodeKind>) -> MethodInfo {
        MethodInfo {
            class,
            code_kind: kind,
            kind_label: "test",
            details: String::new(),
        }
    }

    #[test]
    fn decision_guard_preferencias_y_tope() {
        let code = method(MethodClass::Code, Some(CodeKind::Device));
        let confirm = method(MethodClass::Confirmation, None);
        let stored = method(MethodClass::Stored, None);
        // Confirmación en app preferida salvo -no-mobile.
        assert_eq!(
            decide_guard(&[code.clone(), confirm.clone()], false, 0),
            GuardDecision::WaitOutOfBand
        );
        assert_eq!(
            decide_guard(&[code.clone(), confirm.clone()], true, 0),
            GuardDecision::AskCode(CodeKind::Device)
        );
        // Solo confirmación con -no-mobile: esperar igual.
        assert_eq!(
            decide_guard(&[confirm], true, 0),
            GuardDecision::WaitOutOfBand
        );
        // Machine token / ninguno: esperar polling (no Unsupported).
        assert_eq!(
            decide_guard(&[stored], false, 0),
            GuardDecision::WaitOutOfBand
        );
        assert_eq!(decide_guard(&[], false, 0), GuardDecision::WaitOutOfBand);
        // Código email y tope de 3.
        let email = method(MethodClass::Code, Some(CodeKind::Email));
        assert_eq!(
            decide_guard(&[email.clone()], false, 2),
            GuardDecision::AskCode(CodeKind::Email)
        );
        assert_eq!(
            decide_guard(&[email], false, 3),
            GuardDecision::TooManyAttempts
        );
    }

    #[test]
    fn status_y_logout_borran_refresh_y_guard() {
        let (store, dir) = temp_store("logout");
        // Idempotente sin archivo ni cuenta.
        assert_eq!(store.logout("cuenta").unwrap(), LogoutOutcome::default());
        assert!(store.status("cuenta").unwrap().is_none());
        assert!(store.statuses().unwrap().is_empty());

        store.ensure_machine_id("cuenta").unwrap();
        store
            .set_guard_data("cuenta", "guard-secreto".into())
            .unwrap();
        store
            .set_refresh_token("cuenta", Some("token-secreto".into()), Some(12345))
            .unwrap();
        store.set_guard_data("otra", "guard-otra".into()).unwrap();

        let status = store.status("cuenta").unwrap().unwrap();
        assert_eq!(status.account, "cuenta");
        assert!(status.has_refresh_token && status.has_guard_data);
        assert_eq!(status.steam_id, Some(12345));
        assert_eq!(store.statuses().unwrap().len(), 2);

        // Logout de una cuenta no toca la otra ni deja sus secretos.
        let outcome = store.logout("cuenta").unwrap();
        assert!(outcome.existed && outcome.had_refresh_token && outcome.had_guard_data);
        assert_eq!(outcome.accounts_removed, 1);
        assert!(!outcome.file_removed);
        assert!(store.get("cuenta").unwrap().is_none());
        assert_eq!(
            store.guard_data("otra").unwrap().as_deref(),
            Some("guard-otra")
        );
        let raw = std::fs::read_to_string(store.path()).unwrap();
        assert!(!raw.contains("token-secreto") && !raw.contains("guard-secreto"));

        // Logout total: se va el archivo entero.
        let outcome = store.logout_all().unwrap();
        assert_eq!(outcome.accounts_removed, 1);
        assert!(outcome.file_removed && outcome.had_guard_data);
        assert!(!store.path().exists());
        assert_eq!(store.logout_all().unwrap(), LogoutOutcome::default());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn password_debug_redactado() {
        let p = Password::new("super-secreta".into());
        assert!(!format!("{p:?}").contains("super-secreta"));
    }
}
