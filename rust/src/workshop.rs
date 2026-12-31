//! Workshop (`-pubfile` / `-ugc`): logica pura de resolucion y descarga
//! legacy de archivo unico. La parte de protocolo CM (PublishedFile
//! GetDetails, UGC details, PICS `workshopdepot`, depot key y manifest
//! request code) vive en `cm.rs`, detras del adaptador: ningun tipo de
//! aurelia ni del proto escapa a este modulo, que solo ve tipos propios.
//!
//! Contrato (paridad con el CLI historico, verificado contra el informe
//! de la via C):
//! - `-pubfile`: si el item trae `file_url` es legacy (descarga HTTPS
//!   directa de un archivo); si no, `hcontent_file` es el manifest gid
//!   del depot de workshop de la app.
//! - `-ugc`: el id es un handle UGC. Con sesion autenticada se pide UGC
//!   details por CM; en anonimo Steam no entrega la URL (verificado en
//!   vivo), asi que el id se trata como manifest gid del depot de
//!   workshop, como hacia el clasico.
//! - Colecciones (`children`) no se expanden: error claro, nunca exito
//!   falso.
//! - Rechazos por licencia en sesion anonima salen con los substrings
//!   que BlueStar ya clasifica como "se necesita cuenta dueña":
//!   `AccessDenied`, `No valid depot key`, `No manifest request code`
//!   y `Encountered 401`, siempre con exit 1 (nunca 0 sin archivos).
//! - La `file_url` puede traer token: nunca se loguea completa.

use crate::engine::CancelToken;
use crate::Error;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Tope duro para un archivo legacy de Workshop (streaming a disco, la
/// memoria no crece con el tamaño; el tope corta respuestas absurdas).
pub const MAX_LEGACY_BYTES: u64 = 16 * 1024 * 1024 * 1024;

/// Metadata de un item de Workshop ya convertida a tipos propios
/// (la llena `cm.rs` desde `PublishedFile.GetDetails#1`).
#[derive(Clone, Default)]
pub struct WorkshopDetails {
    pub published_file_id: u64,
    /// EResult de Steam: 1 = OK, 9 = FileNotFound, 15 = AccessDenied.
    pub result: u32,
    pub creator_app_id: Option<u32>,
    pub consumer_app_id: Option<u32>,
    pub filename: Option<String>,
    pub file_size: u64,
    /// URL legacy; puede traer token, no loguear.
    pub file_url: Option<String>,
    pub hcontent_file: u64,
    pub title: Option<String>,
    pub num_children: u32,
}

impl std::fmt::Debug for WorkshopDetails {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkshopDetails")
            .field("published_file_id", &self.published_file_id)
            .field("result", &self.result)
            .field("creator_app_id", &self.creator_app_id)
            .field("consumer_app_id", &self.consumer_app_id)
            .field("filename", &self.filename)
            .field("file_size", &self.file_size)
            .field("file_url_present", &self.file_url.is_some())
            .field("hcontent_file", &self.hcontent_file)
            .field("num_children", &self.num_children)
            .finish()
    }
}

/// Que hay que descargar para un item, una vez resuelta su metadata.
#[derive(Clone, PartialEq, Eq)]
pub enum WorkshopPlan {
    /// Archivo unico legacy: GET HTTPS directo a `file_url`.
    Legacy {
        app_id: u32,
        filename: String,
        file_size: u64,
        file_url: String,
    },
    /// Depot moderno: `gid` es el `hcontent_file` del item y el depot
    /// efectivo sale de `workshopdepot` en PICS (fallback: el app_id).
    Depot { app_id: u32, gid: u64 },
}

impl std::fmt::Debug for WorkshopPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WorkshopPlan::Legacy {
                app_id,
                filename,
                file_size,
                ..
            } => f
                .debug_struct("Legacy")
                .field("app_id", app_id)
                .field("filename", filename)
                .field("file_size", file_size)
                .field("file_url_present", &true)
                .finish(),
            WorkshopPlan::Depot { app_id, gid } => f
                .debug_struct("Depot")
                .field("app_id", app_id)
                .field("gid", gid)
                .finish(),
        }
    }
}

/// App efectiva del item: `consumer_appid` manda (es la app que consume
/// el contenido); si falta, el `-app` pedido; si tampoco, `creator`.
pub fn effective_app_id(details: &WorkshopDetails, requested_app: Option<u32>) -> Option<u32> {
    details
        .consumer_app_id
        .filter(|id| *id != 0)
        .or(requested_app)
        .or(details.creator_app_id.filter(|id| *id != 0))
}

/// Decide el plan de descarga desde la metadata. Puro y testeado sin red.
pub fn plan_from_details(
    details: &WorkshopDetails,
    requested_app: Option<u32>,
) -> Result<WorkshopPlan, Error> {
    let id = details.published_file_id;
    if details.result != 1 {
        return Err(match details.result {
            9 => Error::Config(format!(
                "item de Workshop {id} no encontrado (result 9 FileNotFound): \
                 puede estar borrado o ser privado"
            )),
            15 => Error::Network(format!(
                "AccessDenied al consultar el item de Workshop {id}: \
                 Steam no lo entrega a la sesion anonima; se necesita una \
                 cuenta con acceso al juego"
            )),
            other => Error::Network(format!(
                "Steam devolvio result {other} al consultar el item de Workshop {id}"
            )),
        });
    }
    let app_id = effective_app_id(details, requested_app).ok_or_else(|| {
        Error::Config(format!(
            "no se pudo determinar la app del item de Workshop {id}: pasa -app <id>"
        ))
    })?;
    if let Some(url) = details
        .file_url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
    {
        return Ok(WorkshopPlan::Legacy {
            app_id,
            filename: sanitize_filename(details.filename.as_deref(), id),
            file_size: details.file_size,
            file_url: url.to_string(),
        });
    }
    if details.hcontent_file > 0 {
        return Ok(WorkshopPlan::Depot {
            app_id,
            gid: details.hcontent_file,
        });
    }
    if details.num_children > 0 {
        return Err(Error::Config(format!(
            "el item de Workshop {id} es una coleccion ({} items hijos) y no trae \
             contenido propio: las colecciones no se expanden; descarga cada item \
             por separado con su -pubfile",
            details.num_children
        )));
    }
    Err(Error::Config(format!(
        "Unable to locate manifest ID for published file {id}: el item no trae \
         file_url ni hcontent_file (puede ser una coleccion, un item privado o \
         sin contenido descargable)"
    )))
}

/// Nombre de archivo seguro para la rama legacy: solo el basename, sin
/// rutas ni caracteres peligrosos en Windows/POSIX. Nunca confiar en el
/// `filename` crudo que devuelve Steam.
pub fn sanitize_filename(raw: Option<&str>, fallback_id: u64) -> String {
    let base = raw
        .unwrap_or("")
        .replace('\\', "/")
        .rsplit('/')
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    let mut clean: String = base
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();
    clean = clean.trim_matches(|c| c == '.' || c == ' ').to_string();
    // Reservados de Windows (CON, PRN, AUX, NUL, COM1.., LPT1..).
    let stem = clean.split('.').next().unwrap_or("").to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem[3..].chars().all(|c| c.is_ascii_digit()))
    {
        clean = format!("_{clean}");
    }
    if clean.is_empty() {
        return format!("workshop-{fallback_id}");
    }
    // Tope de longitud conservando la extension.
    const MAX_LEN: usize = 200;
    if clean.len() > MAX_LEN {
        let ext = clean
            .rsplit_once('.')
            .map(|(_, e)| format!(".{e}"))
            .filter(|e| e.len() <= 16)
            .unwrap_or_default();
        let keep = MAX_LEN - ext.len();
        let mut truncated: String = clean.chars().take(keep).collect();
        truncated.push_str(&ext);
        clean = truncated;
    }
    clean
}

/// Valida la URL legacy: solo HTTPS y solo hosts de contenido de Steam.
/// La URL puede traer token, asi que el error nunca la incluye entera.
pub fn validate_legacy_url(url: &str) -> Result<String, Error> {
    let rest = url.strip_prefix("https://").ok_or_else(|| {
        Error::Network(
            "la file_url del item de Workshop no es HTTPS; se rechaza la descarga".into(),
        )
    })?;
    let host = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .split('@')
        .next_back()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let allowed = host == "steamusercontent.com"
        || host.ends_with(".steamusercontent.com")
        || host == "steamusercontent-a.akamaihd.net"
        || host == "steamcdn-a.akamaihd.net";
    if !allowed {
        return Err(Error::Network(format!(
            "la file_url del item de Workshop apunta a un host no permitido ({host}); \
             solo se descarga de hosts de contenido de Steam"
        )));
    }
    Ok(host)
}

/// Busca la depot key provista por el usuario (`-depotkeys`): primero por
/// depot efectivo y despues por app_id (BlueStar indexa la key que conoce
/// por appId, no por workshopdepot).
pub fn pick_provided_key(keys: &[(u32, [u8; 32])], depot_id: u32, app_id: u32) -> Option<[u8; 32]> {
    keys.iter()
        .find(|(id, _)| *id == depot_id)
        .or_else(|| keys.iter().find(|(id, _)| *id == app_id))
        .map(|(_, k)| *k)
}

/// Error de depot key denegada, con los substrings que BlueStar clasifica
/// (`No valid depot key`, y `AccessDenied` si Steam lo dijo asi).
pub fn depot_key_denied(depot_id: u32, app_id: u32, detail: Option<&str>) -> Error {
    let detail = detail.map(|d| format!(" ({d})")).unwrap_or_default();
    Error::Network(format!(
        "No valid depot key for {depot_id}, unable to download{detail}: Steam no \
         entrego la clave del depot de Workshop de la app {app_id} a la sesion \
         anonima. Este item solo lo puede descargar una cuenta de Steam que posea \
         el juego (o pasando la clave con -depotkeys)."
    ))
}

/// Error de manifest request code denegado, con el substring que BlueStar
/// clasifica (`No manifest request code`).
pub fn manifest_code_denied(depot_id: u32, app_id: u32, gid: u64, detail: Option<&str>) -> Error {
    let detail = detail.map(|d| format!(" ({d})")).unwrap_or_default();
    Error::Network(format!(
        "No manifest request code was returned for depot {depot_id} from app \
         {app_id}, manifest {gid}{detail}: Steam no entrego el codigo a la sesion \
         anonima. Este item solo lo puede descargar una cuenta de Steam que posea \
         el juego."
    ))
}

/// Error de manifest rechazado por el CDN (401/403): substring
/// `Encountered 401` que BlueStar clasifica como cuenta dueña requerida.
pub fn manifest_http_denied(depot_id: u32, app_id: u32, gid: u64, status: u16) -> Error {
    Error::Network(format!(
        "Encountered 401 al bajar el manifest {gid} del depot {depot_id} de la app \
         {app_id} (HTTP {status}): el CDN rechazo la sesion anonima. Este item solo \
         lo puede descargar una cuenta de Steam que posea el juego."
    ))
}

/// ¿El detalle de error de Steam es un rechazo de licencia (y no un fallo
/// transitorio de red)? Solo esos se envuelven con los substrings de
/// clasificacion; un timeout no debe disfrazarse de "necesita cuenta".
pub fn is_license_denial(detail: &str) -> bool {
    detail.contains("AccessDenied")
        || detail.contains("InsufficientPrivilege")
        || detail.contains("failed to get manifest request code")
}

/// Extrae `depots/workshopdepot` del buffer PICS (VDF de texto). El parser
/// de aurelia-cdn descarta esa clave, asi que se escanea el buffer crudo
/// con un tokenizer acotado: solo cuenta si la clave cuelga de `depots`.
pub fn parse_workshop_depot(vdf: &[u8]) -> Option<u32> {
    #[derive(PartialEq)]
    enum Tok {
        Str(String),
        Open,
        Close,
    }
    let text = String::from_utf8_lossy(vdf);
    let bytes = text.as_bytes();
    let mut toks: Vec<Tok> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => {
                toks.push(Tok::Open);
                i += 1;
            }
            b'}' => {
                toks.push(Tok::Close);
                i += 1;
            }
            b'"' => {
                let mut s = String::new();
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        i += 1;
                    }
                    // Bytes sueltos de UTF-8: se acumulan tal cual.
                    let ch_len = utf8_len(bytes[i]);
                    let end = (i + ch_len).min(bytes.len());
                    s.push_str(&text[i..end]);
                    i = end;
                }
                i += 1; // comilla de cierre (o fin)
                toks.push(Tok::Str(s));
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            c if c.is_ascii_whitespace() => i += 1,
            _ => {
                let start = i;
                while i < bytes.len()
                    && !bytes[i].is_ascii_whitespace()
                    && bytes[i] != b'{'
                    && bytes[i] != b'}'
                {
                    i += 1;
                }
                toks.push(Tok::Str(text[start..i].to_string()));
            }
        }
    }
    // Recorrido con pila de claves: un Str seguido de Open abre objeto;
    // un Str seguido de Str es clave/valor.
    let mut stack: Vec<String> = Vec::new();
    let mut j = 0usize;
    while j < toks.len() {
        match &toks[j] {
            Tok::Str(key) => match toks.get(j + 1) {
                Some(Tok::Open) => {
                    stack.push(key.clone());
                    j += 2;
                }
                Some(Tok::Str(value)) => {
                    if key == "workshopdepot" && stack.last().map(|s| s.as_str()) == Some("depots")
                    {
                        if let Ok(id) = value.trim().parse::<u32>() {
                            if id != 0 {
                                return Some(id);
                            }
                        }
                    }
                    j += 2;
                }
                _ => j += 1,
            },
            Tok::Close => {
                stack.pop();
                j += 1;
            }
            Tok::Open => j += 1,
        }
    }
    None
}

fn utf8_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first >> 5 == 0b110 {
        2
    } else if first >> 4 == 0b1110 {
        3
    } else if first >> 3 == 0b11110 {
        4
    } else {
        1
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LegacyReport {
    pub path: PathBuf,
    pub bytes: u64,
}

/// Descarga legacy: GET HTTPS directo, streaming a staging en el mismo
/// directorio y rename atomico al destino. Cancelable entre lecturas; al
/// cancelar o fallar no queda ni el parcial ni un destino a medias.
/// `progress(done, total)` con total 0 si Steam no declaro tamaño.
pub fn download_legacy(
    file_url: &str,
    filename: &str,
    output_dir: &Path,
    expected_size: u64,
    cancel: &CancelToken,
    progress: &(dyn Fn(u64, u64) + Send + Sync),
) -> Result<LegacyReport, Error> {
    validate_legacy_url(file_url)?;
    if expected_size > MAX_LEGACY_BYTES {
        return Err(Error::Config(format!(
            "el item legacy declara {expected_size} bytes y supera el tope de \
             {MAX_LEGACY_BYTES} bytes"
        )));
    }
    std::fs::create_dir_all(output_dir)
        .map_err(|e| Error::Io(format!("crear {}: {e}", output_dir.display())))?;
    let dest = output_dir.join(sanitize_filename(Some(filename), 0));
    let staging = output_dir.join(format!(
        ".{}.part-{}",
        dest.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let result = download_legacy_inner(file_url, &staging, expected_size, cancel, progress);
    match result {
        Ok(bytes) => {
            std::fs::rename(&staging, &dest).map_err(|e| {
                let _ = std::fs::remove_file(&staging);
                Error::Io(format!("mover a {}: {e}", dest.display()))
            })?;
            Ok(LegacyReport { path: dest, bytes })
        }
        Err(e) => {
            let _ = std::fs::remove_file(&staging);
            Err(e)
        }
    }
}

fn download_legacy_inner(
    file_url: &str,
    staging: &Path,
    expected_size: u64,
    cancel: &CancelToken,
    progress: &(dyn Fn(u64, u64) + Send + Sync),
) -> Result<u64, Error> {
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    // Provider TLS ring, igual que el motor de chunks. Idempotente.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_per_read(Some(Duration::from_secs(60)))
        .build()
        .new_agent();
    // La URL puede llevar token: los errores nunca la incluyen.
    let mut resp = agent.get(file_url).call().map_err(|e| match e {
        ureq::Error::StatusCode(code) => Error::Network(format!(
            "descarga legacy de Workshop: HTTP {code} (Encountered {code})"
        )),
        _ => Error::Network("descarga legacy de Workshop: error de transporte".into()),
    })?;
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if content_type.starts_with("text/html") {
        return Err(Error::Network(
            "descarga legacy de Workshop: Steam devolvio HTML en vez del archivo \
             (item no accesible en sesion anonima)"
                .into(),
        ));
    }
    let declared = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    let total = if expected_size > 0 {
        expected_size
    } else {
        declared
    };
    if declared > MAX_LEGACY_BYTES {
        return Err(Error::Network(format!(
            "descarga legacy de Workshop: el servidor declara {declared} bytes y \
             supera el tope de {MAX_LEGACY_BYTES}"
        )));
    }
    let mut reader = resp.body_mut().as_reader();
    let mut file = std::fs::File::create(staging)
        .map_err(|e| Error::Io(format!("crear {}: {e}", staging.display())))?;
    let mut done: u64 = 0;
    let mut buf = vec![0u8; 64 * 1024];
    progress(0, total);
    loop {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let n = reader.read(&mut buf).map_err(|_| {
            Error::Network("descarga legacy de Workshop: lectura interrumpida".into())
        })?;
        if n == 0 {
            break;
        }
        done += n as u64;
        if done > MAX_LEGACY_BYTES {
            return Err(Error::Network(format!(
                "descarga legacy de Workshop: supera el tope de {MAX_LEGACY_BYTES} bytes"
            )));
        }
        if expected_size > 0 && done > expected_size {
            return Err(Error::Network(format!(
                "descarga legacy de Workshop: llegaron mas bytes ({done}) que los \
                 declarados por Steam ({expected_size})"
            )));
        }
        file.write_all(&buf[..n])
            .map_err(|e| Error::Io(format!("escribir {}: {e}", staging.display())))?;
        progress(done, total);
    }
    if expected_size > 0 && done != expected_size {
        return Err(Error::Network(format!(
            "descarga legacy de Workshop incompleta: {done} de {expected_size} bytes"
        )));
    }
    file.sync_all()
        .map_err(|e| Error::Io(format!("sync {}: {e}", staging.display())))?;
    progress(done, if total > 0 { total } else { done });
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn details() -> WorkshopDetails {
        WorkshopDetails {
            published_file_id: 148063940,
            result: 1,
            creator_app_id: Some(440),
            consumer_app_id: Some(440),
            filename: Some("steamworkshop/guide/148063940_guide_branding.png".into()),
            file_size: 709153,
            file_url: Some(
                "https://images.steamusercontent.com/ugc/560975922826557870/ABC/".into(),
            ),
            hcontent_file: 560975922826557870,
            title: Some("guia".into()),
            num_children: 0,
        }
    }

    #[test]
    fn plan_legacy_cuando_hay_file_url() {
        let plan = plan_from_details(&details(), None).unwrap();
        assert_eq!(
            plan,
            WorkshopPlan::Legacy {
                app_id: 440,
                filename: "148063940_guide_branding.png".into(),
                file_size: 709153,
                file_url: "https://images.steamusercontent.com/ugc/560975922826557870/ABC/".into(),
            }
        );
    }

    #[test]
    fn plan_depot_sin_file_url_y_app_del_consumer() {
        let mut d = details();
        d.file_url = Some(String::new());
        d.filename = None;
        d.hcontent_file = 8962769804760518083;
        // Sin -app: la app sale del consumer_appid.
        assert_eq!(
            plan_from_details(&d, None).unwrap(),
            WorkshopPlan::Depot {
                app_id: 440,
                gid: 8962769804760518083
            }
        );
        // consumer manda sobre el -app pedido si difieren.
        assert_eq!(
            plan_from_details(&d, Some(730)).unwrap(),
            WorkshopPlan::Depot {
                app_id: 440,
                gid: 8962769804760518083
            }
        );
        // Sin consumer, vale el -app pedido.
        d.consumer_app_id = None;
        assert_eq!(
            plan_from_details(&d, Some(730)).unwrap(),
            WorkshopPlan::Depot {
                app_id: 730,
                gid: 8962769804760518083
            }
        );
    }

    #[test]
    fn plan_errores_honestos() {
        let mut d = details();
        d.result = 9;
        let e = plan_from_details(&d, Some(440)).unwrap_err().to_string();
        assert!(e.contains("no encontrado"), "{e}");
        d.result = 15;
        let e = plan_from_details(&d, Some(440)).unwrap_err().to_string();
        assert!(e.contains("AccessDenied"), "{e}");
        // Coleccion sin contenido propio.
        let mut d = details();
        d.file_url = None;
        d.hcontent_file = 0;
        d.num_children = 12;
        let e = plan_from_details(&d, Some(440)).unwrap_err().to_string();
        assert!(e.contains("coleccion"), "{e}");
        // Sin nada descargable.
        d.num_children = 0;
        let e = plan_from_details(&d, Some(440)).unwrap_err().to_string();
        assert!(e.contains("Unable to locate manifest ID"), "{e}");
    }

    #[test]
    fn sanitize_nombres_peligrosos() {
        assert_eq!(sanitize_filename(Some("../../etc/passwd"), 1), "passwd");
        assert_eq!(sanitize_filename(Some("a\\b\\c.zip"), 1), "c.zip");
        assert_eq!(sanitize_filename(Some(".."), 42), "workshop-42");
        assert_eq!(sanitize_filename(None, 42), "workshop-42");
        assert_eq!(sanitize_filename(Some(""), 42), "workshop-42");
        assert_eq!(sanitize_filename(Some("CON.zip"), 1), "_CON.zip");
        assert_eq!(sanitize_filename(Some("a:b*c?.zip"), 1), "a_b_c_.zip");
        assert_eq!(sanitize_filename(Some("  mod v2.zip  "), 1), "mod v2.zip");
        let long = format!("{}.zip", "x".repeat(300));
        let out = sanitize_filename(Some(&long), 1);
        assert!(out.len() <= 200 && out.ends_with(".zip"), "{out}");
    }

    #[test]
    fn validate_url_solo_https_steam() {
        assert!(validate_legacy_url("https://images.steamusercontent.com/ugc/1/2/").is_ok());
        assert!(validate_legacy_url("https://steamusercontent-a.akamaihd.net/ugc/1").is_ok());
        assert!(validate_legacy_url("http://images.steamusercontent.com/ugc/1").is_err());
        assert!(validate_legacy_url("https://evil.example.com/ugc/1").is_err());
        assert!(validate_legacy_url("https://steamusercontent.com.evil.com/ugc/1").is_err());
        // El error no filtra la URL (puede traer token).
        let e = validate_legacy_url("https://evil.example.com/x?token=secreto")
            .unwrap_err()
            .to_string();
        assert!(!e.contains("secreto"), "{e}");
    }

    #[test]
    fn pick_key_por_depot_y_por_app() {
        let keys = vec![(440u32, [1u8; 32]), (1234u32, [2u8; 32])];
        // BlueStar indexa por appId aunque el depot efectivo sea otro.
        assert_eq!(pick_provided_key(&keys, 9999, 440), Some([1u8; 32]));
        // El depot efectivo manda si hay clave para el.
        assert_eq!(pick_provided_key(&keys, 1234, 440), Some([2u8; 32]));
        assert_eq!(pick_provided_key(&keys, 9999, 730), None);
    }

    #[test]
    fn errores_con_substrings_clasificables() {
        let e = depot_key_denied(431960, 431960, Some("AccessDenied")).to_string();
        assert!(e.contains("No valid depot key"), "{e}");
        assert!(e.contains("AccessDenied"), "{e}");
        assert!(e.contains("cuenta"), "{e}");
        let e = manifest_code_denied(440, 440, 123, None).to_string();
        assert!(e.contains("No manifest request code"), "{e}");
        let e = manifest_http_denied(440, 440, 123, 401).to_string();
        assert!(e.contains("Encountered 401"), "{e}");
        assert!(is_license_denial(
            "Remote returned an error code: AccessDenied"
        ));
        assert!(!is_license_denial("depot key: timeout"));
    }

    #[test]
    fn parse_workshopdepot_vdf() {
        let vdf = br#"
"440"
{
    "common" { "name" "Team Fortress 2" }
    "depots"
    {
        "441" { "manifests" { "public" { "gid" "111" } } }
        "workshopdepot" "123456"
        "branches" { "public" { "buildid" "1" } }
    }
}
"#;
        assert_eq!(parse_workshop_depot(vdf), Some(123456));
        // Sin la clave: None (fallback al app_id).
        let vdf = br#""440" { "depots" { "441" { } } }"#;
        assert_eq!(parse_workshop_depot(vdf), None);
        // workshopdepot fuera de depots no cuenta.
        let vdf = br#""440" { "common" { "workshopdepot" "999" } "depots" { } }"#;
        assert_eq!(parse_workshop_depot(vdf), None);
        // Cero = sin depot de workshop declarado.
        let vdf = br#""440" { "depots" { "workshopdepot" "0" } }"#;
        assert_eq!(parse_workshop_depot(vdf), None);
        assert_eq!(parse_workshop_depot(b""), None);
        assert_eq!(parse_workshop_depot(b"basura sin llaves"), None);
    }

    #[test]
    fn legacy_cancelado_no_deja_residuales() {
        let dir = std::env::temp_dir().join(format!("ddm-workshop-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cancel = CancelToken::new();
        cancel.cancel();
        let err = download_legacy(
            "https://images.steamusercontent.com/ugc/1/2/",
            "archivo.zip",
            &dir,
            10,
            &cancel,
            &|_, _| {},
        )
        .unwrap_err();
        assert!(matches!(err, Error::Cancelled));
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .map(|rd| rd.filter_map(|e| e.ok()).collect())
            .unwrap_or_default();
        assert!(leftovers.is_empty(), "quedaron residuales: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
