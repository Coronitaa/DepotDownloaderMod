//! Parser de CLI compatible con los flags observables del
//! DepotDownloaderMod .NET (los que BlueStar y los usuarios ya usan).
//! Los secretos nunca se aceptan por argv en los caminos nuevos: la
//! depot key viene del archivo `-depotkeys` y el token, cuando exista
//! sesion CM, por stdin/entorno. `-password` se parsea por compatibilidad
//! pero se rechaza con error explicito.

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
    pub version: bool,
    pub help: bool,
}

pub const HELP: &str = "\
DepotDownloaderMod (Rust) - motor de depots de Steam

Uso: DepotDownloaderMod -app <id> [opciones]

Opciones compatibles con el CLI historico:
  -app <#>              AppID a descargar
  -depot <#>            DepotID especifico
  -manifest <id>        ManifestID (requiere -depot)
  -manifestfile <file>  Manifest local .manifest (sin esto: sesion CM anonima)
  -depotkeys <file>     Archivo de claves depotId;hexKey por linea
  -dir <path>           Carpeta destino
  -username <user>      Usuario Steam (login con cuenta: todavia no)
  -pubfile <#>          PublishedFileId de Workshop
  -ugc <#>              UGC ID de Workshop
  -branch <name>        Rama (default public)
  -os <os>              windows | macos | linux
  -osarch <arch>        32 | 64
  -language <lang>      Idioma preferido (default english)
  -filelist <file>      Filtro de archivos
  -validate             Verificar archivos existentes por SHA-1
  -manifest-only        Solo mostrar el manifest, sin descargar chunks
  -max-downloads <#>    Chunks concurrentes (default 8, max 32)
  -use-lancache         Rutear por LanCache local
  -remember-password    Persistir token de sesion
  -qr                   Login por QR
  -debug                Log detallado
  --json-progress       Progreso como JSON lines en stdout
  -V, --version         Version

Entorno:
  DDM_CDN_BASE          Base del CDN de chunks (fixture local / LanCache),
                        override del descubrimiento CM. Sin -manifestfile la
                        sesion CM anonima resuelve PICS, depot key, request
                        code y servidores CDN (apps/depots publicos).
  DDM_DEPOT_KEY         Depot key hex por entorno (alternativa a -depotkeys).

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
                     el login interactivo llega con la sesion CM"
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
            "-branch" => out.branch = Some(next_value(args, &mut i, arg)?.into()),
            "-branchpassword" | "-apptoken" | "-packagetoken" => {
                // Se consumen por compatibilidad de parseo pero no se
                // guardan ni se usan hasta que exista sesion CM; avisar.
                let _ = next_value(args, &mut i, arg)?;
                eprintln!(
                    "aviso: {arg} se ignora en esta version (sin sesion CM todavia); \
                     no pases secretos por argv"
                );
            }
            "-os" => out.os = Some(next_value(args, &mut i, arg)?.into()),
            "-osarch" => out.osarch = Some(next_value(args, &mut i, arg)?.into()),
            "-language" => out.language = Some(next_value(args, &mut i, arg)?.into()),
            "-filelist" => out.filelist = Some(next_value(args, &mut i, arg)?.into()),
            "-loginid" => {
                let _ = next_value(args, &mut i, arg)?;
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
