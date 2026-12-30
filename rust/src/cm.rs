//! Capa CM de Steam (feature `cm`): sesion anonima, PICS, depot key,
//! manifest request code y descubrimiento de CDN, detras de un adaptador
//! propio sobre `aurelia-steam-vent` + `aurelia-steam-cdn`
//! (GPL-3.0-or-later). Ningun tipo de aurelia escapa de este modulo: todo
//! se convierte a tipos nuestros apenas llega, para que la costura sea
//! reemplazable. Los chunks los baja nuestro motor (`engine`), no aurelia.
//!
//! Hallazgos del spike en vivo (2026-12-30) que este adaptador incorpora:
//! - El transporte WS por defecto de aurelia ignora `https_proxy`; tras un
//!   proxy HTTP obligatorio hay que tunelizar con CONNECT propio usando
//!   `UnAuthenticatedConnection::from_sender_receiver`.
//! - Aurelia no reintenta la conexion: un CM puede aceptar y colgar, asi
//!   que timeout corto por intento + retry rotando CM es obligatorio.
//! - `branches` de PICS viene siempre vacio: las branches se derivan del
//!   campo `branch` de cada manifest.
//! - La URL del manifest lleva el request code y la del chunk puede llevar
//!   auth token: nunca se loguean URLs completas ni valores de key/code.

use crate::engine::CancelToken;
use crate::manifest::{parse_manifest, Manifest};
use crate::Error;
use std::sync::Arc;
use std::time::Duration;

use aurelia_steam_cdn::CDNClient;
use base64::Engine as _;
use bytes::{Bytes, BytesMut};
use futures_util::{SinkExt, StreamExt, TryStreamExt};
use steam_vent::connection::UnAuthenticatedConnection;
use steam_vent::{Connection, NetworkError, ServerList};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

const CONNECT_ATTEMPTS: usize = 10;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const STEP_TIMEOUT: Duration = Duration::from_secs(30);
const PICS_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_MANIFEST_BYTES: usize = 64 * 1024 * 1024;
const MAX_CDN_BASES: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CmManifestInfo {
    pub branch: String,
    pub gid: u64,
    pub size: u64,
    pub download: u64,
    pub encrypted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CmDepot {
    pub depot_id: u32,
    pub manifests: Vec<CmManifestInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CmApp {
    pub app_id: u32,
    pub app_name: Option<String>,
    pub depots: Vec<CmDepot>,
}

/// Todo lo que el motor necesita para bajar un depot resuelto por CM.
/// `depot_key` y `cdn_auth_token` son secretos: no loguear, no argv.
pub struct ResolvedDepot {
    pub app_id: u32,
    pub app_name: Option<String>,
    pub depot_id: u32,
    pub branch: String,
    pub gid: u64,
    pub manifest: Manifest,
    pub depot_key: Option<[u8; 32]>,
    /// Bases HTTPS del CDN en orden de preferencia (weighted_load).
    pub cdn_bases: Vec<String>,
    pub cdn_auth_token: Option<String>,
}

impl std::fmt::Debug for ResolvedDepot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedDepot")
            .field("app_id", &self.app_id)
            .field("depot_id", &self.depot_id)
            .field("branch", &self.branch)
            .field("gid", &self.gid)
            .field("depot_key_present", &self.depot_key.is_some())
            .field("cdn_bases", &self.cdn_bases.len())
            .field("cdn_auth_token_present", &self.cdn_auth_token.is_some())
            .finish()
    }
}

/// Elige depot + manifest de la info PICS. Puro y testeado sin red.
/// - Con `depot_id`: ese depot, error si no existe o no tiene el branch.
/// - Sin `depot_id`: depots con manifest en el branch; si hay exactamente
///   uno se elige, si hay varios error listandolos (el caller decide
///   plataforma/idioma, como hace BlueStar con su catalogo).
/// - `manifest_id` pisa el gid del branch (descarga de version vieja).
pub fn select_depot_manifest(
    app: &CmApp,
    depot_id: Option<u32>,
    branch: &str,
    manifest_id: Option<u64>,
) -> Result<(u32, CmManifestInfo), Error> {
    let branch = if branch.is_empty() { "public" } else { branch };
    let candidates: Vec<&CmDepot> = app
        .depots
        .iter()
        .filter(|d| depot_id.map(|id| d.depot_id == id).unwrap_or(true))
        .collect();
    if let Some(id) = depot_id {
        if candidates.is_empty() {
            return Err(Error::Config(format!(
                "el depot {id} no existe en la app {} segun PICS",
                app.app_id
            )));
        }
    }
    let mut matches: Vec<(u32, CmManifestInfo)> = Vec::new();
    for depot in &candidates {
        if let Some(m) = depot.manifests.iter().find(|m| m.branch == branch) {
            matches.push((depot.depot_id, m.clone()));
        }
    }
    if matches.is_empty() {
        let branches: Vec<&str> = candidates
            .iter()
            .flat_map(|d| d.manifests.iter().map(|m| m.branch.as_str()))
            .collect();
        return Err(Error::Config(format!(
            "sin manifest para branch '{branch}' en la app {} (branches vistos: {})",
            app.app_id,
            if branches.is_empty() {
                "ninguno".to_string()
            } else {
                branches.join(", ")
            }
        )));
    }
    if matches.len() > 1 && depot_id.is_none() {
        let ids: Vec<String> = matches.iter().map(|(id, _)| id.to_string()).collect();
        return Err(Error::Config(format!(
            "la app {} tiene varios depots en branch '{branch}' ({}); elegi uno con -depot",
            app.app_id,
            ids.join(", ")
        )));
    }
    let (chosen_depot, mut info) = matches.into_iter().next().unwrap();
    if info.encrypted && manifest_id.is_none() {
        return Err(Error::NotImplemented(format!(
            "branch '{branch}' protegido con password: no soportado todavia"
        )));
    }
    if let Some(gid) = manifest_id {
        info.gid = gid;
    }
    Ok((chosen_depot, info))
}

/// El manifest que sirve el CDN viene en un zip de una sola entrada.
/// Devuelve el contenido de la primera entrada (stored o deflate).
pub fn unwrap_manifest_container(data: &[u8]) -> Result<Vec<u8>, Error> {
    if !data.starts_with(b"PK\x03\x04") {
        return Ok(data.to_vec());
    }
    if data.len() < 30 {
        return Err(Error::Manifest("zip de manifest truncado".into()));
    }
    let method = u16::from_le_bytes(data[8..10].try_into().unwrap());
    let comp_size = u32::from_le_bytes(data[18..22].try_into().unwrap()) as usize;
    let name_len = u16::from_le_bytes(data[26..28].try_into().unwrap()) as usize;
    let extra_len = u16::from_le_bytes(data[28..30].try_into().unwrap()) as usize;
    let start = 30 + name_len + extra_len;
    if start > data.len() {
        return Err(Error::Manifest("zip de manifest fuera de rango".into()));
    }
    // comp_size puede venir en 0 con data descriptor; en ese caso el
    // cuerpo deflate se lee hasta agotar el stream.
    let body = if comp_size > 0 && start + comp_size <= data.len() {
        &data[start..start + comp_size]
    } else {
        &data[start..]
    };
    use std::io::Read;
    match method {
        0 => Ok(body.to_vec()),
        8 => {
            let mut decoder = flate2::read::DeflateDecoder::new(body);
            let mut out = Vec::new();
            decoder
                .by_ref()
                .take(MAX_MANIFEST_BYTES as u64 + 1)
                .read_to_end(&mut out)
                .map_err(|e| Error::Manifest(format!("deflate de manifest: {e}")))?;
            if out.len() > MAX_MANIFEST_BYTES {
                return Err(Error::Manifest("manifest supera el tope".into()));
            }
            Ok(out)
        }
        other => Err(Error::Manifest(format!(
            "metodo zip no soportado en manifest: {other}"
        ))),
    }
}

fn check_cancel(cancel: &CancelToken) -> Result<(), Error> {
    if cancel.is_cancelled() {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

/// Parsea `https_proxy`/`HTTPS_PROXY`: (userinfo opcional, host:puerto).
/// Nunca loguear el userinfo.
fn parse_proxy(raw: &str) -> Option<(Option<String>, String)> {
    let rest = raw.split("://").nth(1).unwrap_or(raw);
    let rest = rest.trim_end_matches('/');
    if rest.is_empty() {
        return None;
    }
    match rest.rsplit_once('@') {
        Some((u, h)) => Some((Some(u.to_string()), h.to_string())),
        None => Some((None, rest.to_string())),
    }
}

fn proxy_from_env() -> Option<(Option<String>, String)> {
    std::env::var("https_proxy")
        .or_else(|_| std::env::var("HTTPS_PROXY"))
        .ok()
        .and_then(|v| parse_proxy(&v))
}

/// Login anonimo tunelizando el WebSocket del CM por proxy HTTP CONNECT.
/// El transporte por defecto de aurelia ignora el proxy del entorno.
async fn anonymous_via_proxy(
    server_list: &ServerList,
    userinfo: Option<&str>,
    proxy_hostport: &str,
) -> Result<Connection, String> {
    let ws_url = server_list.pick_ws(); // wss://host:443/cmsocket/
    let ws_hostport = ws_url
        .trim_start_matches("wss://")
        .split('/')
        .next()
        .ok_or("ws url invalida")?
        .to_string();
    let ws_host = ws_hostport.split(':').next().unwrap_or("").to_string();

    let mut tcp = tokio::net::TcpStream::connect(proxy_hostport)
        .await
        .map_err(|e| format!("tcp proxy: {e}"))?;
    let mut req = format!(
        "CONNECT {ws_hostport} HTTP/1.1\r\nHost: {ws_hostport}\r\nProxy-Connection: Keep-Alive\r\n"
    );
    if let Some(u) = userinfo {
        let b64 = base64::engine::general_purpose::STANDARD.encode(u);
        req.push_str(&format!("Proxy-Authorization: Basic {b64}\r\n"));
    }
    req.push_str("\r\n");
    tcp.write_all(req.as_bytes())
        .await
        .map_err(|e| format!("CONNECT write: {e}"))?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = tcp
            .read(&mut byte)
            .await
            .map_err(|e| format!("CONNECT read: {e}"))?;
        if n == 0 {
            return Err("CONNECT: proxy cerro sin respuesta".into());
        }
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") || head.len() > 8192 {
            break;
        }
    }
    let status = String::from_utf8_lossy(&head)
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    if !status.contains(" 200") {
        return Err(format!("CONNECT rechazado: {status}"));
    }

    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let tls_config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(tls_config));
    let server_name = rustls::pki_types::ServerName::try_from(ws_host)
        .map_err(|e| format!("server_name: {e}"))?;
    let tls = connector
        .connect(server_name, tcp)
        .await
        .map_err(|e| format!("tls cm: {e}"))?;
    let (stream, _resp) = tokio_tungstenite::client_async(&ws_url, tls)
        .await
        .map_err(|e| format!("ws handshake: {e}"))?;
    let (raw_write, raw_read) = stream.split();
    let sender = raw_write.with(|msg: BytesMut| {
        std::future::ready(Ok::<_, NetworkError>(
            tokio_tungstenite::tungstenite::Message::binary(msg),
        ))
    });
    let receiver = raw_read
        .map_err(NetworkError::from)
        .map_ok(tokio_tungstenite::tungstenite::Message::into_data)
        .map_ok(Bytes::from)
        .map_ok(BytesMut::from);
    let unauth = UnAuthenticatedConnection::from_sender_receiver(sender, receiver)
        .await
        .map_err(|e| format!("from_sender_receiver: {e}"))?;
    unauth
        .anonymous()
        .await
        .map_err(|e| format!("anonymous: {e}"))
}

async fn connect_anonymous(cancel: &CancelToken) -> Result<Arc<Connection>, Error> {
    check_cancel(cancel)?;
    let server_list = timeout(STEP_TIMEOUT, ServerList::discover())
        .await
        .map_err(|_| Error::Network("descubrimiento de servidores CM: timeout".into()))?
        .map_err(|e| Error::Network(format!("descubrimiento de servidores CM: {e}")))?;
    let proxy = proxy_from_env();
    let mut last_err = String::new();
    for _attempt in 0..CONNECT_ATTEMPTS {
        check_cancel(cancel)?;
        let fut = async {
            match &proxy {
                Some((userinfo, hostport)) => {
                    anonymous_via_proxy(&server_list, userinfo.as_deref(), hostport).await
                }
                None => Connection::anonymous(&server_list)
                    .await
                    .map_err(|e| e.to_string()),
            }
        };
        match timeout(CONNECT_TIMEOUT, fut).await {
            Ok(Ok(conn)) => return Ok(Arc::new(conn)),
            Ok(Err(e)) => last_err = e,
            Err(_) => last_err = "timeout esperando al CM".into(),
        }
    }
    Err(Error::Network(format!(
        "login anonimo fallo tras {CONNECT_ATTEMPTS} intentos rotando CM: {last_err}"
    )))
}

async fn resolve_anonymous_async(
    app_id: u32,
    depot_id: Option<u32>,
    branch: &str,
    manifest_id: Option<u64>,
    cancel: &CancelToken,
) -> Result<ResolvedDepot, Error> {
    let connection = connect_anonymous(cancel).await?;
    check_cancel(cancel)?;
    let cell_id = connection.cell_id();
    let cdn = timeout(STEP_TIMEOUT, CDNClient::discover(connection))
        .await
        .map_err(|_| Error::Network("descubrimiento CDN: timeout".into()))?
        .map_err(|e| Error::Network(format!("descubrimiento CDN: {e}")))?;

    check_cancel(cancel)?;
    let apps = timeout(PICS_TIMEOUT, cdn.get_depots(vec![app_id]))
        .await
        .map_err(|_| Error::Network("PICS: timeout".into()))?
        .map_err(|e| Error::Network(format!("PICS app {app_id}: {e}")))?;
    // Convertir tipos de aurelia a los nuestros apenas llegan.
    let app = apps
        .into_iter()
        .next()
        .map(|a| CmApp {
            app_id: a.app_id,
            app_name: a
                .app_name
                .map(|n| n.trim_matches('"').to_string())
                .filter(|n| !n.is_empty()),
            depots: a
                .depots
                .into_iter()
                .map(|d| CmDepot {
                    depot_id: d.depot_id,
                    manifests: d
                        .manifests
                        .into_iter()
                        .filter_map(|m| {
                            m.gid().map(|gid| CmManifestInfo {
                                branch: m.branch.clone(),
                                gid,
                                size: m.size.parse().unwrap_or(0),
                                download: m.download.parse().unwrap_or(0),
                                encrypted: m.encrypted,
                            })
                        })
                        .collect(),
                })
                .collect(),
        })
        .ok_or_else(|| Error::Config(format!("PICS no devolvio la app {app_id}")))?;
    let (depot_id, info) = select_depot_manifest(&app, depot_id, branch, manifest_id)?;
    let gid = info.gid;

    check_cancel(cancel)?;
    let depot_key = timeout(STEP_TIMEOUT, cdn.get_depot_decryption_key(app_id, depot_id))
        .await
        .map_err(|_| Error::Network("depot key: timeout".into()))?
        .map_err(|e| Error::Network(format!("depot key depot {depot_id}: {e}")))?;

    check_cancel(cancel)?;
    let request_code = timeout(
        STEP_TIMEOUT,
        cdn.get_manifest_request_code(app_id, depot_id, gid),
    )
    .await
    .map_err(|_| Error::Network("manifest request code: timeout".into()))?
    .map_err(|e| Error::Network(format!("manifest request code: {e}")))?;

    check_cancel(cancel)?;
    let mut servers = timeout(
        STEP_TIMEOUT,
        aurelia_steam_cdn::web_api::content_service::get_servers_for_steam_pipe(cell_id),
    )
    .await
    .map_err(|_| Error::Network("servidores CDN: timeout".into()))?
    .map_err(|e| Error::Network(format!("servidores CDN: {e}")))?;
    servers.retain(|s| s.https);
    servers.sort_by_key(|s| s.weighted_load);
    if servers.is_empty() {
        return Err(Error::Network(
            "Steam no devolvio servidores CDN HTTPS".into(),
        ));
    }
    let cdn_auth_token = servers.iter().find_map(|s| s.auth_token.clone());
    let cdn_bases: Vec<String> = servers
        .iter()
        .take(MAX_CDN_BASES)
        .map(|s| {
            if s.port == 443 {
                format!("https://{}", s.host)
            } else {
                format!("https://{}:{}", s.host, s.port)
            }
        })
        .collect();

    // Manifest bytes por cuenta propia (aurelia no los expone) y parse con
    // nuestro parser. La URL lleva el request code: nunca loguearla.
    check_cancel(cancel)?;
    let client = reqwest::Client::builder()
        .timeout(STEP_TIMEOUT)
        .build()
        .map_err(|e| Error::Network(format!("cliente HTTP manifest: {}", e.without_url())))?;
    let mut manifest = None;
    let mut last_err = String::new();
    for base in &cdn_bases {
        check_cancel(cancel)?;
        let url = format!("{base}/depot/{depot_id}/manifest/{gid}/5/{request_code}");
        match client.get(&url).send().await {
            Ok(resp) if resp.status().is_success() => match resp.bytes().await {
                Ok(bytes) if bytes.len() <= MAX_MANIFEST_BYTES => {
                    if std::env::var("DDM_DEBUG_MANIFEST").is_ok() {
                        eprintln!(
                            "debug manifest zip_len={} head={:02x?}",
                            bytes.len(),
                            &bytes[..bytes.len().min(16)]
                        );
                        if let Ok(raw) = unwrap_manifest_container(&bytes) {
                            eprintln!(
                                "debug manifest raw_len={} head={:02x?}",
                                raw.len(),
                                &raw[..raw.len().min(32)]
                            );
                            let mut pos = 0usize;
                            while pos + 8 <= raw.len() {
                                let magic =
                                    u32::from_le_bytes(raw[pos..pos + 4].try_into().unwrap());
                                let len =
                                    u32::from_le_bytes(raw[pos + 4..pos + 8].try_into().unwrap());
                                eprintln!("debug section @{pos} magic={magic:#010x} len={len}");
                                if magic == 0xd64b_f064 {
                                    break;
                                }
                                pos += 8 + len as usize;
                            }
                        }
                    }
                    match unwrap_manifest_container(&bytes).and_then(|raw| parse_manifest(&raw)) {
                        Ok(m) => {
                            manifest = Some(m);
                            break;
                        }
                        Err(e) => last_err = e.to_string(),
                    }
                }
                Ok(_) => last_err = "manifest supera el tope".into(),
                Err(e) => last_err = format!("lectura manifest: {}", e.without_url()),
            },
            Ok(resp) => last_err = format!("manifest HTTP {}", resp.status().as_u16()),
            Err(e) => last_err = format!("manifest GET: {}", e.without_url()),
        }
    }
    let mut manifest = manifest
        .ok_or_else(|| Error::Network(format!("no se pudo bajar el manifest {gid}: {last_err}")))?;
    if manifest.depot_id == 0 {
        manifest.depot_id = depot_id;
    }
    if manifest.gid == 0 {
        manifest.gid = gid;
    }

    Ok(ResolvedDepot {
        app_id,
        app_name: app.app_name,
        depot_id,
        branch: info.branch,
        gid,
        manifest,
        depot_key,
        cdn_bases,
        cdn_auth_token,
    })
}

/// Resuelve un depot por sesion CM anonima (sin cuenta): PICS, depot key,
/// manifest request code, servidores CDN y manifest parseado. Bloqueante
/// para el caller; adentro corre un runtime tokio acotado (2 workers) que
/// muere al volver. Apps que exigen cuenta/token fallan con error honesto.
pub fn resolve_anonymous(
    app_id: u32,
    depot_id: Option<u32>,
    branch: &str,
    manifest_id: Option<u64>,
    cancel: &CancelToken,
) -> Result<ResolvedDepot, Error> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| Error::Io(format!("runtime CM: {e}")))?;
    runtime.block_on(resolve_anonymous_async(
        app_id,
        depot_id,
        branch,
        manifest_id,
        cancel,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app_fixture() -> CmApp {
        CmApp {
            app_id: 480,
            app_name: Some("Spacewar".into()),
            depots: vec![
                CmDepot {
                    depot_id: 229006,
                    manifests: vec![],
                },
                CmDepot {
                    depot_id: 481,
                    manifests: vec![
                        CmManifestInfo {
                            branch: "previous".into(),
                            gid: 111,
                            size: 10,
                            download: 5,
                            encrypted: false,
                        },
                        CmManifestInfo {
                            branch: "public".into(),
                            gid: 222,
                            size: 20,
                            download: 8,
                            encrypted: false,
                        },
                    ],
                },
            ],
        }
    }

    #[test]
    fn select_public_default_y_branch() {
        let app = app_fixture();
        let (depot, info) = select_depot_manifest(&app, None, "public", None).unwrap();
        assert_eq!((depot, info.gid), (481, 222));
        let (_, info) = select_depot_manifest(&app, Some(481), "previous", None).unwrap();
        assert_eq!(info.gid, 111);
        // manifest_id pisa el gid del branch.
        let (_, info) = select_depot_manifest(&app, Some(481), "public", Some(999)).unwrap();
        assert_eq!(info.gid, 999);
    }

    #[test]
    fn select_errores_honestos() {
        let app = app_fixture();
        assert!(select_depot_manifest(&app, Some(123), "public", None).is_err());
        assert!(select_depot_manifest(&app, None, "beta", None).is_err());
        let mut multi = app_fixture();
        multi.depots.push(CmDepot {
            depot_id: 482,
            manifests: vec![CmManifestInfo {
                branch: "public".into(),
                gid: 333,
                size: 1,
                download: 1,
                encrypted: false,
            }],
        });
        // Varios depots sin -depot: error listandolos, no eleccion silenciosa.
        assert!(select_depot_manifest(&multi, None, "public", None).is_err());
        assert!(select_depot_manifest(&multi, Some(482), "public", None).is_ok());
    }

    #[test]
    fn unwrap_zip_stored_y_passthrough() {
        assert_eq!(unwrap_manifest_container(b"raw").unwrap(), b"raw");
        // Zip local stored de una entrada "a.manifest" con cuerpo "hola".
        let mut zip = Vec::new();
        zip.extend_from_slice(b"PK\x03\x04");
        zip.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]); // ver/flags/metodo/hora/fecha
        zip.extend_from_slice(&0u32.to_le_bytes()); // crc
        zip.extend_from_slice(&4u32.to_le_bytes()); // comp
        zip.extend_from_slice(&4u32.to_le_bytes()); // orig
        zip.extend_from_slice(&10u16.to_le_bytes()); // name len
        zip.extend_from_slice(&0u16.to_le_bytes()); // extra len
        zip.extend_from_slice(b"a.manifest");
        zip.extend_from_slice(b"hola");
        assert_eq!(unwrap_manifest_container(&zip).unwrap(), b"hola");
    }

    #[test]
    fn parse_proxy_con_y_sin_userinfo() {
        assert_eq!(
            parse_proxy("http://127.0.0.1:3130"),
            Some((None, "127.0.0.1:3130".into()))
        );
        assert_eq!(
            parse_proxy("http://user:pass@proxy.local:8080/"),
            Some((Some("user:pass".into()), "proxy.local:8080".into()))
        );
        assert_eq!(parse_proxy(""), None);
    }
}
