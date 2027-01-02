//! Parser de CLI compatible con los flags observables del
//! DepotDownloaderMod .NET (los que BlueStar y los usuarios ya usan).
//! Los secretos nunca se aceptan por argv en los caminos nuevos: la
//! depot key viene del archivo `-depotkeys`; la contraseña de cuenta
//! llega por `DDM_PASSWORD`, `DDM_PASSWORD_FILE` o prompt sin eco en la
//! terminal, y el refresh token vive en el almacén de sesión (ver
//! `auth`). `-password` se parsea por compatibilidad pero se rechaza.

use crate::Error;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CliArgs {
    pub app_id: Option<u32>,
    pub depot_id: Option<u32>,
    pub manifest_id: Option<u64>,
    pub manifest_file: Option<String>,
    pub depot_keys_file: Option<String>,
    pub dir: Option<String>,
    pub username: Option<String>,
    pub login_id: Option<u32>,
    pub pubfile: Option<u64>,
    pub ugc: Option<u64>,
    pub branch: Option<String>,
    pub os: Option<String>,
    pub osarch: Option<String>,
    pub language: Option<String>,
    pub filelist: Option<String>,
    pub validate: bool,
    pub manifest_only: bool,
    pub max_downloads: usize,
    pub use_lancache: bool,
    pub remember_password: bool,
    pub qr: bool,
    pub no_mobile: bool,
    pub all_platforms: bool,
    pub all_languages: bool,
    pub debug: bool,
    pub json_progress: bool,
    pub previous_manifest: Option<String>,
    pub no_delta: bool,
    pub no_delete: bool,
    pub version: bool,
    pub help: bool,
    /// Modo login-solo: autenticar y guardar sesión, sin descargar.
    pub login_only: bool,
    /// Modo logout local: borrar refresh token/guard_data guardados.
    pub logout: bool,
    /// Modo estado local de sesión, sin red ni descargar.
    pub auth_status: bool,
}

/// Modo de autenticación sin descarga (`-login-only`/`-logout`/
/// `-auth-status`), mutuamente excluyentes entre sí y con descargar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthMode {
    LoginOnly,
    Logout,
    Status,
}

/// Valida la combinación de modos de autenticación. Puro, sin red:
/// `Ok(None)` = corrida de descarga normal.
pub fn validate_auth_mode(args: &CliArgs) -> Result<Option<AuthMode>, Error> {
    let modes = [
        (args.login_only, AuthMode::LoginOnly, "-login-only"),
        (args.logout, AuthMode::Logout, "-logout"),
        (args.auth_status, AuthMode::Status, "-auth-status"),
    ];
    let active: Vec<_> = modes.iter().filter(|(on, _, _)| *on).collect();
    if args.qr && args.username.is_some() {
        return Err(Error::Config(
            "-qr no se combina con -username: la cuenta sale del escaneo".into(),
        ));
    }
    if active.is_empty() {
        return Ok(None);
    }
    if active.len() > 1 {
        return Err(Error::Config(
            "-login-only, -logout y -auth-status son mutuamente excluyentes".into(),
        ));
    }
    let (_, mode, flag) = active[0];
    if args.qr && args.username.is_some() {
        return Err(Error::Config(
            "-qr no se combina con -username: la cuenta sale del escaneo".into(),
        ));
    }
    if args.qr && *mode != AuthMode::LoginOnly {
        return Err(Error::Config(
            "-qr solo aplica a -login-only o a una descarga".into(),
        ));
    }
    if *mode == AuthMode::LoginOnly
        && !args.qr
        && args.username.as_deref().map(str::trim).unwrap_or("").is_empty()
    {
        return Err(Error::Config(
            "-login-only requiere -username <cuenta> o -qr".into(),
        ));
    }
    // Nada de descarga en estos modos: combinarlos sería fingir que se
    // baja algo o ignorar flags en silencio.
    let descarga = args.app_id.is_some()
        || args.depot_id.is_some()
        || args.manifest_id.is_some()
        || args.manifest_file.is_some()
        || args.depot_keys_file.is_some()
        || args.dir.is_some()
        || args.pubfile.is_some()
        || args.ugc.is_some()
        || args.branch.is_some()
        || args.os.is_some()
        || args.osarch.is_some()
        || args.language.is_some()
        || args.filelist.is_some()
        || args.validate
        || args.manifest_only
        || args.use_lancache
        || args.all_platforms
        || args.all_languages
        || args.previous_manifest.is_some()
        || args.no_delta
        || args.no_delete;
    if descarga {
        return Err(Error::Config(format!(
            "{flag} no se combina con opciones de descarga (-app/-depot/-pubfile/-ugc/-branch/-dir/...); correlo solo, con -username si aplica"
        )));
    }
    Ok(Some(*mode))
}

pub const HELP: &str = "\
DepotDownloaderMod (Rust) - motor de depots de Steam

Uso: DepotDownloaderMod -app <id> [opciones]
     DepotDownloaderMod [-app <id>] -pubfile <id> -dir <path>   (Workshop)
     DepotDownloaderMod -app <id> -ugc <id> -dir <path>        (Workshop)
     DepotDownloaderMod -login-only -username <cuenta>   (solo login)
     DepotDownloaderMod -login-only -qr                  (login QR)
     DepotDownloaderMod -logout [-username <cuenta>]     (borra sesion local)
     DepotDownloaderMod -auth-status [-username <cuenta>] (estado local)

Opciones compatibles con el CLI historico:
  -app <#>              AppID a descargar
  -depot <#>            DepotID especifico
  -manifest <id>        ManifestID (requiere -depot)
  -manifestfile <file>  Manifest local .manifest (sin esto: sesion CM
                        anonima o con cuenta segun -username)
  -depotkeys <file>     Archivo de claves depotId;hexKey por linea
  -dir <path>           Carpeta destino
  -username <user>      Usuario Steam: login con cuenta (password por
                        DDM_PASSWORD, DDM_PASSWORD_FILE o prompt sin eco;
                        token guardado si hubo -remember-password).
                        Aplica a depot, branch protegida y Workshop.
  -loginid <#>          ID de sesion CM (default: estable propio, != 0)
  -no-mobile            No esperar confirmacion en la app; pedir codigo Guard
  -pubfile <#>          PublishedFileId de Workshop: resuelve el item por CM
                        (legacy file_url = descarga directa; moderno = depot
                        de workshop). -app puede omitirse: sale del item.
                        Tiene precedencia sobre -ugc si vienen ambos.
  -ugc <#>              UGC ID de Workshop: con -username pide UGC details
                        por CM (legacy); en sesion anonima trata el id como
                        manifest gid del depot de workshop (requiere -app;
                        Steam no entrega UGC details a anonimo, el legacy
                        se baja con -pubfile)
  -branch <name>        Rama (default public); alias historico: -beta
  -login-only           Solo login con -username, sin descargar: verifica
                        la sesion (token guardado o password por
                        DDM_PASSWORD/DDM_PASSWORD_FILE/prompt + Guard) y
                        guarda el refresh token para corridas siguientes
                        (implica -remember-password). No se combina con
                        opciones de descarga.
  -logout               Borra la sesion local guardada (refresh token y
                        guard_data): la de -username, o todas si se omite.
                        Sin red; no revoca nada del lado de Steam.
  -auth-status          Estado local de la sesion guardada (presencia de
                        refresh token/guard_data y steam_id, sin valores
                        ni red): la de -username, o todas si se omite.
  -os <os>              windows | macos | linux
  -osarch <arch>        32 | 64
  -language <lang>      Idioma preferido (default english)
  -filelist <file>      Filtro de archivos
  -validate             Verificar archivos existentes por SHA-1
  -previous-manifest <file>  Manifest anterior para delta (.manifest v4/v5 o JSON guardado)
  -no-delta             Sin reuso delta (descarga completa; igual registra el instalado)
  -no-delete            No borrar archivos obsoletos del manifest anterior
  -manifest-only        Solo mostrar el manifest, sin descargar chunks
  -max-downloads <#>    Chunks concurrentes (default 8, max 32)
  -use-lancache         Rutear por LanCache local
  -remember-password    Persistir refresh token en el almacen de sesion
  -qr                   Login por QR con la app de Steam (sin -username;
                        la cuenta sale del escaneo). Muestra el QR en
                        terminal o evento qr_challenge con --json-progress.
                        Con -remember-password guarda la sesion.
  -debug                Log detallado
  --json-progress       Progreso como JSON lines en stdout
  -V, --version         Version

Entorno:
  DDM_CDN_BASE          Base del CDN de chunks (fixture local / LanCache),
                        override del descubrimiento CM. Sin -manifestfile la
                        sesion CM (anonima o con cuenta) resuelve PICS,
                        depot key, request code y servidores CDN.
  DDM_DEPOT_KEY         Depot key hex por entorno (alternativa a -depotkeys).
  DDM_PASSWORD          Contrasena de la cuenta -username (nunca argv).
  DDM_PASSWORD_FILE     Archivo con la contrasena (recomendado 0600).
  DDM_GUARD_CODE        Codigo Steam Guard de un solo uso.
  DDM_SESSION_FILE      Ruta del almacen de sesion (refresh token +
                        guard_data por cuenta, JSON 0600 en Unix).
                        Default: $XDG_DATA_HOME/depotdownloader-mod/session.json
                        o ~/.local/share/... (Windows: %APPDATA%\\DepotDownloaderMod).
  DDM_SIDECAR=1         Modo sidecar: stdin es cancelacion, sin prompts;
                        login solo con token guardado o DDM_PASSWORD(_FILE).
  DDM_BRANCH_PASSWORD   Password de branch protegida por entorno (nunca argv).
  DDM_BRANCH_PASSWORD_FILE
                        Archivo con la password de branch (recomendado
                        0600). Sin entorno ni archivo, prompt sin eco en
                        la terminal de control (/dev/tty o CONIN$).
                        -branchpassword y -betapassword por argv se
                        rechazan como -password, sin filtrar el valor.

Workshop: en sesion anonima descargan los items legacy y los de apps
gratuitas/que permiten anonimo; un item de juego pago falla con error
honesto (exit 1, No valid depot key / No manifest request code) y con
-username de una cuenta duena baja por la misma sesion. -depotkeys
acepta la clave indexada por depot de workshop o por appId. Sin -dir,
el depot va a depots/<depot>/<gid> y el legacy a workshop/<app>/<item>/.
Salidas: 0 ok, 1 error, 2 uso/config, 3 cancelado, 4 no implementado
(branch protegida sin password), 5 fallo de autenticacion.

Cancelacion: Ctrl+C, o escribir 'cancel' en stdin. El proceso siempre
termina y deja state de resume; nunca quedan procesos huerfanos.
";

fn next_value<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, Error> {
    *i += 1;
    args.get(*i)
        .map(|s| s.as_str())
        .ok_or_else(|| Error::Config(format!("{flag} requiere un valor")))
}

pub fn parse_args(args: &[String]) -> Result<CliArgs, Error> {
    let mut out = CliArgs {
        max_downloads: crate::engine::DEFAULT_MAX_CONCURRENT,
        ..Default::default()
    };
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        // Compatibilidad: el host de BlueStar antepone --depotdownloader.
        match arg {
            "--depotdownloader" => {}
            "-V" | "--version" => out.version = true,
            "-h" | "--help" | "-help" => out.help = true,
            "-app" => {
                out.app_id = Some(
                    next_value(args, &mut i, arg)?
                        .parse()
                        .map_err(|_| Error::Config("-app debe ser un numero".into()))?,
                )
            }
            "-depot" => {
                out.depot_id = Some(
                    next_value(args, &mut i, arg)?
                        .parse()
                        .map_err(|_| Error::Config("-depot debe ser un numero".into()))?,
                )
            }
            "-manifest" => {
                out.manifest_id = Some(
                    next_value(args, &mut i, arg)?
                        .parse()
                        .map_err(|_| Error::Config("-manifest debe ser un numero".into()))?,
                )
            }
            "-manifestfile" => out.manifest_file = Some(next_value(args, &mut i, arg)?.into()),
            "-depotkeys" => out.depot_keys_file = Some(next_value(args, &mut i, arg)?.into()),
            "-dir" => out.dir = Some(next_value(args, &mut i, arg)?.into()),
            "-username" => out.username = Some(next_value(args, &mut i, arg)?.into()),
            "-password" => {
                return Err(Error::Config(
                    "-password por argv no se acepta (visible en la lista de procesos); \
                     usa DDM_PASSWORD, DDM_PASSWORD_FILE o el prompt sin eco"
                        .into(),
                ))
            }
            "-pubfile" => {
                out.pubfile = Some(
                    next_value(args, &mut i, arg)?
                        .parse()
                        .map_err(|_| Error::Config("-pubfile debe ser un numero".into()))?,
                )
            }
            "-ugc" => {
                out.ugc = Some(
                    next_value(args, &mut i, arg)?
                        .parse()
                        .map_err(|_| Error::Config("-ugc debe ser un numero".into()))?,
                )
            }
            // -beta es el alias historico de -branch.
            "-branch" | "-beta" => out.branch = Some(next_value(args, &mut i, arg)?.into()),
            "-branchpassword" | "-betapassword" => {
                return Err(Error::Config(format!(
                    "{arg} por argv no se acepta (visible en la lista de \
                     procesos); pasa la password por DDM_BRANCH_PASSWORD, \
                     DDM_BRANCH_PASSWORD_FILE o el prompt sin eco"
                )))
            }
            "-login-only" | "--login-only" => out.login_only = true,
            "-logout" | "--logout" => out.logout = true,
            "-auth-status" | "--auth-status" => out.auth_status = true,
            "-apptoken" | "-packagetoken" => {
                // Se consumen por compatibilidad de parseo pero no se
                // guardan ni se usan; avisar.
                let _ = next_value(args, &mut i, arg)?;
                eprintln!("aviso: {arg} se ignora en esta version; no pases secretos por argv");
            }
            "-previous-manifest" => {
                out.previous_manifest = Some(next_value(args, &mut i, arg)?.into())
            }
            "-no-delta" => out.no_delta = true,
            "-no-delete" => out.no_delete = true,
            "-os" => out.os = Some(next_value(args, &mut i, arg)?.into()),
            "-osarch" => out.osarch = Some(next_value(args, &mut i, arg)?.into()),
            "-language" => out.language = Some(next_value(args, &mut i, arg)?.into()),
            "-filelist" => out.filelist = Some(next_value(args, &mut i, arg)?.into()),
            "-loginid" => {
                out.login_id = Some(
                    next_value(args, &mut i, arg)?
                        .parse()
                        .map_err(|_| Error::Config("-loginid debe ser un numero".into()))?,
                )
            }
            "-max-downloads" => {
                out.max_downloads = next_value(args, &mut i, arg)?
                    .parse()
                    .map_err(|_| Error::Config("-max-downloads debe ser un numero".into()))?
            }
            "-validate" => out.validate = true,
            "-manifest-only" => out.manifest_only = true,
            "-use-lancache" => out.use_lancache = true,
            "-remember-password" => out.remember_password = true,
            "-qr" => out.qr = true,
            "-no-mobile" => out.no_mobile = true,
            "-all-platforms" => out.all_platforms = true,
            "-all-languages" => out.all_languages = true,
            "-debug" => out.debug = true,
            "--json-progress" => out.json_progress = true,
            other => {
                return Err(Error::Config(format!(
                    "argumento desconocido: {other} (ver --help)"
                )))
            }
        }
        i += 1;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn username_loginid_y_flags_auth() {
        let a = parse_args(&args(&[
            "-app",
            "480",
            "-username",
            "cuenta",
            "-loginid",
            "42",
            "-remember-password",
            "-no-mobile",
        ]))
        .unwrap();
        assert_eq!(a.username.as_deref(), Some("cuenta"));
        assert_eq!(a.login_id, Some(42));
        assert!(a.remember_password && a.no_mobile && !a.qr);
        assert!(parse_args(&args(&["-app", "480", "-loginid", "x"])).is_err());
    }

    #[test]
    fn password_por_argv_rechazada_sin_filtrar() {
        let err = parse_args(&args(&["-app", "480", "-password", "secreta"]))
            .unwrap_err()
            .to_string();
        assert!(!err.contains("secreta"), "{err}");
        assert!(err.contains("DDM_PASSWORD"), "{err}");
    }

    #[test]
    fn branchpassword_por_argv_rechazada_sin_filtrar() {
        let err = parse_args(&args(&["-app", "480", "-branchpassword", "secreta"]))
            .unwrap_err()
            .to_string();
        assert!(!err.contains("secreta"), "{err}");
        assert!(err.contains("DDM_BRANCH_PASSWORD"), "{err}");
    }

    #[test]
    fn beta_alias_y_betapassword_rechazada_sin_filtrar() {
        let a = parse_args(&args(&["-app", "480", "-beta", "beta-rama"])).unwrap();
        assert_eq!(a.branch.as_deref(), Some("beta-rama"));
        // -branch y -beta: gana el último, como cualquier flag repetido.
        let a = parse_args(&args(&["-beta", "una", "-branch", "otra"])).unwrap();
        assert_eq!(a.branch.as_deref(), Some("otra"));
        let err = parse_args(&args(&["-app", "480", "-betapassword", "secreta"]))
            .unwrap_err()
            .to_string();
        assert!(!err.contains("secreta"), "{err}");
        assert!(err.contains("DDM_BRANCH_PASSWORD_FILE"), "{err}");
        assert!(err.contains("-betapassword"), "{err}");
    }

    #[test]
    fn modos_auth_parseo_y_validacion() {
        let a = parse_args(&args(&["-login-only", "-username", "cuenta"])).unwrap();
        assert_eq!(validate_auth_mode(&a).unwrap(), Some(AuthMode::LoginOnly));
        let a = parse_args(&args(&["--logout", "-username", "cuenta"])).unwrap();
        assert_eq!(validate_auth_mode(&a).unwrap(), Some(AuthMode::Logout));
        let a = parse_args(&args(&["-auth-status"])).unwrap();
        assert_eq!(validate_auth_mode(&a).unwrap(), Some(AuthMode::Status));
        // Descarga normal: sin modo.
        let a = parse_args(&args(&["-app", "480"])).unwrap();
        assert_eq!(validate_auth_mode(&a).unwrap(), None);
        // login-only sin cuenta, modos mezclados y modo + descarga: config.
        for v in [
            vec!["-login-only"],
            vec!["-login-only", "-username", "  "],
            vec!["-logout", "-auth-status"],
            vec!["-login-only", "-username", "cuenta", "-app", "480"],
            vec!["-logout", "-pubfile", "123"],
            vec!["-auth-status", "-beta", "rama"],
        ] {
            let a = parse_args(&args(&v)).unwrap();
            assert!(validate_auth_mode(&a).is_err(), "{v:?}");
        }
    }

    #[test]
    fn flags_workshop_y_delta() {
        let a = parse_args(&args(&[
            "-pubfile",
            "123",
            "-ugc",
            "456",
            "-previous-manifest",
            "prev.manifest",
            "-no-delta",
            "-no-delete",
        ]))
        .unwrap();
        assert_eq!(a.pubfile, Some(123));
        assert_eq!(a.ugc, Some(456));
        assert_eq!(a.previous_manifest.as_deref(), Some("prev.manifest"));
        assert!(a.no_delta && a.no_delete);
    }
}
