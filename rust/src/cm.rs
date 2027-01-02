//! Capa CM de Steam (feature `cm`): una sola costura de sesion, anonima
//! o con cuenta segun `AuthOptions` (usuario/contrasena + Steam Guard, o
//! refresh token guardado; ver `auth`), sobre la que se resuelven depots
//! (PICS propio, branch protegida con password, depot key, manifest
//! request code, descubrimiento CDN) y Workshop (`-pubfile`/`-ugc`:
//! PublishedFile.GetDetails, UGC details, `workshopdepot` del mismo PICS
//! propio). Adaptador propio sobre `aurelia-steam-vent` +
//! `aurelia-steam-cdn` (GPL-3.0-or-later) y mensajes proto de
//! `aurelia-steam-vent-proto` (MIT): ningun tipo de aurelia ni del proto
//! escapa de este modulo, todo se convierte a tipos nuestros apenas
//! llega. Los chunks los baja nuestro motor (`engine`), no aurelia.
//!
//! Branch protegida: aurelia no expone CheckAppBetaPassword, private
//! beta ni `branch_password_hash`, asi que el PICS es propio (token +
//! product info conservando el KV crudo y el access token, de donde
//! tambien sale `workshopdepot` y `encryptedmanifests`) y las llamadas
//! van por `Connection::job`/`service_method` genericos. La password de
//! branch llega solo por entorno `DDM_BRANCH_PASSWORD`, archivo
//! `DDM_BRANCH_PASSWORD_FILE` o prompt sin eco en la terminal de control
//! (`/dev/tty` o `CONIN$`, el mismo mecanismo que la contraseña de
//! cuenta), nunca por argv, y ni password ni hash se loguean. Lo mismo para
//! la contrasena de cuenta (`DDM_PASSWORD`/`DDM_PASSWORD_FILE`/prompt).
//!
//! Hallazgos del spike en vivo (2026-12-30) que este adaptador incorpora:
//! - El transporte WS por defecto de aurelia ignora `https_proxy`; tras un
//!   proxy HTTP obligatorio hay que tunelizar con CONNECT propio usando
//!   `UnAuthenticatedConnection::from_sender_receiver`.
//! - Aurelia no reintenta la conexion: un CM puede aceptar y colgar, asi
//!   que timeout corto por intento + retry rotando CM es obligatorio.
//!   Con cuenta el retry es solo de transporte, antes de mandar
//!   credenciales (reintentar el login dispara rate limit/captcha).
//! - La URL del manifest lleva el request code y la del chunk puede llevar
//!   auth token: nunca se loguean URLs completas ni valores de key/code.

use crate::auth::{
    choose_auth_plan, env_password_present, password_file_present, password_from_env_or_file,
    prompt_password, prompt_secret, read_secret_file, tty_available, AuthPlan, Password,
    SessionGuardStore, SessionStore, SteamGuardHandler,
};
use crate::engine::CancelToken;
use crate::manifest::{parse_manifest, Manifest};
use crate::Error;
use std::sync::Arc;
use std::time::Duration;

use aurelia_steam_cdn::CDNClient;
use base64::Engine as _;
use bytes::{Bytes, BytesMut};
use futures_util::{SinkExt, StreamExt, TryStreamExt};
use steam_vent::auth::{ClientInfo, MachineId, RefreshToken, RefreshTokenError};
use steam_vent::connection::UnAuthenticatedConnection;
use steam_vent::{
    Connection, ConnectionError, ConnectionTrait, EResult, LoginError, NetworkError, ServerList,
};
use steam_vent_proto::steammessages_clientserver_2::{
    CMsgClientCheckAppBetaPassword, CMsgClientCheckAppBetaPasswordResponse,
};
use steam_vent_proto::steammessages_clientserver_appinfo::{
    cmsg_client_picsproduct_info_request::AppInfo as PicsAppInfoRequest,
    CMsgClientPICSAccessTokenRequest, CMsgClientPICSAccessTokenResponse,
    CMsgClientPICSPrivateBetaRequest, CMsgClientPICSPrivateBetaResponse,
    CMsgClientPICSProductInfoRequest, CMsgClientPICSProductInfoResponse,
};
use steam_vent_proto::steammessages_auth_steamclient::{
    CAuthentication_BeginAuthSessionViaQR_Request, CAuthentication_BeginAuthSessionViaQR_Response,
    CAuthentication_DeviceDetails, CAuthentication_PollAuthSessionStatus_Request,
    CAuthentication_PollAuthSessionStatus_Response, EAuthTokenPlatformType,
};
use steam_vent_proto::steammessages_contentsystem_steamclient::CContentServerDirectory_GetManifestRequestCode_Request;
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
    /// `None` si el gid viene cifrado (`encryptedmanifests`) y todavia
    /// no se descifro con el hash de la branch.
    pub gid: Option<u64>,
    pub size: u64,
    pub download: u64,
    pub encrypted: bool,
    pub encrypted_gid: Option<[u8; 16]>,
    pub encrypted_size: Option<[u8; 16]>,
    pub encrypted_download: Option<[u8; 16]>,
}

impl CmManifestInfo {
    #[cfg(test)]
    fn plain(branch: String, gid: u64, size: u64, download: u64) -> Self {
        Self {
            branch,
            gid: Some(gid),
            size,
            download,
            encrypted: false,
            encrypted_gid: None,
            encrypted_size: None,
            encrypted_download: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CmDepot {
    pub depot_id: u32,
    pub manifests: Vec<CmManifestInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CmBranch {
    pub name: String,
    pub pwd_required: bool,
    pub build_id: u64,
    pub description: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CmApp {
    pub app_id: u32,
    pub app_name: Option<String>,
    pub depots: Vec<CmDepot>,
    pub branches: Vec<CmBranch>,
    /// La app declara branches privadas/ocultas (private beta).
    pub private_branches: bool,
    /// `depots/workshopdepot` de PICS: depot donde viven los items
    /// modernos de Workshop de esta app, si lo declara.
    pub workshop_depot: Option<u32>,
}

impl CmApp {
    pub fn branch_pwd_required(&self, branch: &str) -> bool {
        self.branches
            .iter()
            .any(|b| b.name == branch && b.pwd_required)
    }
}

/// Todo lo que el motor necesita para bajar un depot resuelto por CM.
/// `depot_key` y `cdn_auth_token` son secretos: no loguear, no argv.
pub struct ResolvedDepot {
    /// Cuenta autenticada, si la sesion fue con `-username`.
    pub account: Option<String>,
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
            .field("authenticated", &self.account.is_some())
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

// ---- password de branch: solo entorno o prompt TTY, nunca argv ----

/// Password de branch en claro. Debug redactado, borrado best-effort al
/// salir de scope, nunca en errores ni logs.
pub struct BranchPassword(String);

impl BranchPassword {
    pub fn new(password: String) -> Option<Self> {
        if password.is_empty() {
            None
        } else {
            Some(Self(password))
        }
    }
    /// Via principal para sidecar/Blood: el padre pone el entorno del
    /// hijo; no aparece en argv ni en logs.
    pub fn from_env() -> Option<Self> {
        std::env::var("DDM_BRANCH_PASSWORD")
            .ok()
            .and_then(Self::new)
    }
    /// Entorno o archivo `DDM_BRANCH_PASSWORD_FILE` (avisa si en Unix no
    /// es 0600; nunca loguea el contenido). Archivo definido pero
    /// ilegible/vacio es error de configuracion, no silencio: seguir
    /// sin password daria un exit 4 enganoso.
    pub fn from_env_or_file() -> Result<Option<Self>, Error> {
        if let Some(p) = Self::from_env() {
            return Ok(Some(p));
        }
        match std::env::var("DDM_BRANCH_PASSWORD_FILE") {
            Ok(path) if !path.trim().is_empty() => Ok(Self::new(read_secret_file(
                &path,
                "DDM_BRANCH_PASSWORD_FILE",
                false,
            )?)),
            _ => Ok(None),
        }
    }
    fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for BranchPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BranchPassword(<redacted>)")
    }
}

impl Drop for BranchPassword {
    fn drop(&mut self) {
        // Best-effort: pisar los bytes antes de liberar.
        unsafe {
            for byte in self.0.as_mut_vec().iter_mut() {
                *byte = 0;
            }
        }
    }
}

/// Prompt sin eco en la terminal de control, reutilizando el mecanismo
/// de la contraseña de cuenta (`auth::prompt_secret`): termios sobre
/// `/dev/tty` en Unix y `SetConsoleMode` sobre `CONIN$` en Windows.
/// Sin terminal o con entrada vacia devuelve `None`: quedan el entorno
/// y el archivo. La rama Windows no esta verificada en Windows real.
pub fn prompt_branch_password(branch: &str) -> Option<BranchPassword> {
    let line = prompt_secret(&format!("Password de la branch '{branch}': ")).ok()?;
    BranchPassword::new(line)
}

/// Branch desbloqueada: el hash de 32 bytes es la clave que descifra el
/// gid y va como `branch_password_hash` en el request code. Secreto:
/// Debug redactado, nunca loguear.
pub struct UnlockedBranch {
    pub name: String,
    password_hash: [u8; 32],
}

impl UnlockedBranch {
    fn hash_hex(&self) -> String {
        crate::manifest::hex(&self.password_hash)
    }
}

impl std::fmt::Debug for UnlockedBranch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UnlockedBranch")
            .field("name", &self.name)
            .field("password_hash", &"<redacted>")
            .finish()
    }
}

impl Drop for UnlockedBranch {
    fn drop(&mut self) {
        self.password_hash = [0u8; 32];
    }
}

/// Descifra un valor de `encryptedmanifests` (`encrypted_gid_2` y
/// hermanos): AES-256-ECB/PKCS7 con el hash de branch como clave; el
/// plaintext es el u64 en little-endian (o digitos ASCII, forma vieja).
pub fn decrypt_encrypted_value(block: &[u8; 16], password_hash: &[u8; 32]) -> Result<u64, Error> {
    use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyInit};
    let mut buf = *block;
    let plain = ecb::Decryptor::<aes::Aes256>::new(password_hash.into())
        .decrypt_padded_mut::<Pkcs7>(&mut buf)
        .map_err(|_| {
            Error::Config("no se pudo descifrar el gid de la branch (hash incorrecto?)".into())
        })?;
    if plain.len() == 8 {
        return Ok(u64::from_le_bytes(plain.try_into().unwrap()));
    }
    if let Ok(text) = std::str::from_utf8(plain) {
        if let Ok(value) = text.trim().parse::<u64>() {
            return Ok(value);
        }
    }
    Err(Error::Config(
        "gid descifrado de la branch con formato inesperado".into(),
    ))
}

fn parse_hash_hex(s: &str) -> Option<[u8; 32]> {
    let s = s.trim();
    if s.len() != 64 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// Respuesta de CheckAppBetaPassword -> branches desbloqueadas. Puro.
/// `eresult` 1 = OK; cualquier otro es rechazo (password incorrecta, o
/// la sesion anonima no alcanza para esta app: no se distingue en vivo
/// todavia y el mensaje lo dice).
pub(crate) fn unlocked_from_response(
    response: &CMsgClientCheckAppBetaPasswordResponse,
) -> Result<Vec<UnlockedBranch>, Error> {
    let eresult = response.eresult.unwrap_or(0);
    if eresult != 1 {
        return Err(Error::Config(format!(
            "password de branch rechazada (eresult {eresult}); puede ser incorrecta \
             o que la branch exija sesion con cuenta"
        )));
    }
    let mut out = Vec::new();
    for entry in &response.betapasswords {
        let name = entry.betaname.clone().unwrap_or_default();
        let hash = entry
            .betapassword
            .as_deref()
            .and_then(parse_hash_hex)
            .ok_or_else(|| {
                Error::Config(format!("hash de branch '{name}' con formato inesperado"))
            })?;
        out.push(UnlockedBranch {
            name,
            password_hash: hash,
        });
    }
    Ok(out)
}

pub(crate) fn check_app_beta_password_request(
    app_id: u32,
    password: &BranchPassword,
) -> CMsgClientCheckAppBetaPassword {
    CMsgClientCheckAppBetaPassword {
        app_id: Some(app_id),
        betapassword: Some(password.expose().to_string()),
        ..Default::default()
    }
}

pub(crate) fn private_beta_request(
    app_id: u32,
    access_token: u64,
    branch: &str,
    unlocked: &UnlockedBranch,
) -> CMsgClientPICSPrivateBetaRequest {
    CMsgClientPICSPrivateBetaRequest {
        appid: Some(app_id),
        access_token: Some(access_token),
        beta_name: Some(branch.to_string()),
        password_hash: Some(unlocked.password_hash.to_vec()),
        ..Default::default()
    }
}

/// Request code con `app_branch`/`branch_password_hash` cuando hay branch
/// protegida desbloqueada; para public sin hash, como el camino clasico.
pub(crate) fn manifest_request_code_request(
    app_id: u32,
    depot_id: u32,
    gid: u64,
    branch: &str,
    unlocked: Option<&UnlockedBranch>,
) -> CContentServerDirectory_GetManifestRequestCode_Request {
    CContentServerDirectory_GetManifestRequestCode_Request {
        app_id: Some(app_id),
        depot_id: Some(depot_id),
        manifest_id: Some(gid),
        app_branch: if branch == "public" && unlocked.is_none() {
            None
        } else {
            Some(branch.to_string())
        },
        branch_password_hash: unlocked.map(|u| u.hash_hex()),
        ..Default::default()
    }
}

// ---- KeyValues (texto de appinfo PICS y binario de private beta) ----

#[derive(Clone, Debug, PartialEq)]
enum Kv {
    Str(String),
    Obj(Vec<(String, Kv)>),
}

impl Kv {
    fn get(&self, key: &str) -> Option<&Kv> {
        match self {
            Kv::Obj(entries) => entries
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(key))
                .map(|(_, v)| v),
            Kv::Str(_) => None,
        }
    }
    fn as_str(&self) -> Option<&str> {
        match self {
            Kv::Str(s) => Some(s),
            Kv::Obj(_) => None,
        }
    }
    fn as_obj(&self) -> Option<&Vec<(String, Kv)>> {
        match self {
            Kv::Obj(entries) => Some(entries),
            Kv::Str(_) => None,
        }
    }
    fn str_field(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(|v| v.as_str())
    }
}

fn kv_from_value(value: &keyvalues_parser::Value<'_>) -> Kv {
    match value {
        keyvalues_parser::Value::Str(s) => Kv::Str(s.to_string()),
        keyvalues_parser::Value::Obj(obj) => Kv::Obj(
            obj.0
                .iter()
                .flat_map(|(k, values)| {
                    values
                        .iter()
                        .map(move |v| (k.to_string(), kv_from_value(v)))
                })
                .collect(),
        ),
    }
}

fn parse_kv_text(text: &str) -> Result<Kv, Error> {
    let vdf = keyvalues_parser::parse(text)
        .map_err(|e| Error::Config(format!("KeyValues de PICS ilegible: {e}")))?;
    Ok(kv_from_value(&vdf.value))
}

/// KeyValues binario de Valve (depot_section de private beta): secuencia
/// de (tipo u8, clave NUL-terminada, valor) cerrada con tipo 8.
/// Tipos: 0 objeto, 1 string, 2 int32, 3 float32, 4 int32, 5 wstring
/// UTF-16, 6 int32 (color), 7 uint64, 8 fin.
fn parse_kv_binary(data: &[u8]) -> Result<Kv, Error> {
    fn cstr(data: &[u8], pos: &mut usize) -> Result<String, Error> {
        let start = *pos;
        while *pos < data.len() && data[*pos] != 0 {
            *pos += 1;
        }
        if *pos >= data.len() || *pos - start > 64 * 1024 {
            return Err(Error::Config("KeyValues binario truncado".into()));
        }
        let text = String::from_utf8_lossy(&data[start..*pos]).into_owned();
        *pos += 1;
        Ok(text)
    }
    fn take<'a>(data: &'a [u8], pos: &mut usize, n: usize) -> Result<&'a [u8], Error> {
        let end = pos
            .checked_add(n)
            .filter(|e| *e <= data.len())
            .ok_or_else(|| Error::Config("KeyValues binario truncado".into()))?;
        let out = &data[*pos..end];
        *pos = end;
        Ok(out)
    }
    fn parse_obj(data: &[u8], pos: &mut usize, depth: usize) -> Result<Kv, Error> {
        if depth > 32 {
            return Err(Error::Config("KeyValues binario demasiado anidado".into()));
        }
        let mut entries = Vec::new();
        loop {
            if *pos >= data.len() {
                break;
            }
            let kind = data[*pos];
            *pos += 1;
            if kind == 8 {
                break;
            }
            let key = cstr(data, pos)?;
            let value = match kind {
                0 => parse_obj(data, pos, depth + 1)?,
                1 => Kv::Str(cstr(data, pos)?),
                2 | 4 | 6 => {
                    let raw = take(data, pos, 4)?;
                    Kv::Str(i32::from_le_bytes(raw.try_into().unwrap()).to_string())
                }
                3 => {
                    let raw = take(data, pos, 4)?;
                    Kv::Str(f32::from_le_bytes(raw.try_into().unwrap()).to_string())
                }
                5 => {
                    let mut units = Vec::new();
                    loop {
                        let raw = take(data, pos, 2)?;
                        let unit = u16::from_le_bytes(raw.try_into().unwrap());
                        if unit == 0 {
                            break;
                        }
                        units.push(unit);
                        if units.len() > 64 * 1024 {
                            return Err(Error::Config(
                                "KeyValues binario: wstring demasiado largo".into(),
                            ));
                        }
                    }
                    Kv::Str(String::from_utf16_lossy(&units))
                }
                7 => {
                    let raw = take(data, pos, 8)?;
                    Kv::Str(u64::from_le_bytes(raw.try_into().unwrap()).to_string())
                }
                other => {
                    return Err(Error::Config(format!(
                        "KeyValues binario: tipo desconocido {other}"
                    )))
                }
            };
            entries.push((key, value));
        }
        Ok(Kv::Obj(entries))
    }
    let mut pos = 0usize;
    parse_obj(data, &mut pos, 0)
}

fn decode_hex16(s: &str) -> Option<[u8; 16]> {
    let s = s.trim();
    if s.len() != 32 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn parse_manifests_into(depot: &mut CmDepot, manifests: &Kv, encrypted: bool) {
    let Some(entries) = manifests.as_obj() else {
        return;
    };
    for (branch, value) in entries {
        let Some(obj) = value.as_obj().map(|_| value) else {
            continue;
        };
        let gid_raw = obj.str_field("gid").unwrap_or_default();
        let size_raw = obj.str_field("size").unwrap_or_default();
        let download_raw = obj.str_field("download").unwrap_or_default();
        // Forma actual: encrypted_gid_2/size_2/download_2 en hex de
        // 16 bytes. Forma vieja: gid/size/download con hex.
        let encrypted_gid = obj
            .str_field("encrypted_gid_2")
            .and_then(decode_hex16)
            .or_else(|| {
                if encrypted {
                    decode_hex16(gid_raw)
                } else {
                    None
                }
            });
        let encrypted_size = obj
            .str_field("encrypted_size_2")
            .and_then(decode_hex16)
            .or_else(|| {
                if encrypted {
                    decode_hex16(size_raw)
                } else {
                    None
                }
            });
        let encrypted_download = obj
            .str_field("encrypted_download_2")
            .and_then(decode_hex16)
            .or_else(|| {
                if encrypted {
                    decode_hex16(download_raw)
                } else {
                    None
                }
            });
        depot.manifests.push(CmManifestInfo {
            branch: branch.clone(),
            gid: gid_raw.parse::<u64>().ok(),
            size: size_raw.parse().unwrap_or(0),
            download: download_raw.parse().unwrap_or(0),
            encrypted: encrypted || encrypted_gid.is_some(),
            encrypted_gid,
            encrypted_size,
            encrypted_download,
        });
    }
}

fn parse_depot_obj(depot_id: u32, value: &Kv) -> CmDepot {
    let mut depot = CmDepot {
        depot_id,
        manifests: Vec::new(),
    };
    if let Some(manifests) = value.get("manifests") {
        parse_manifests_into(&mut depot, manifests, false);
    }
    if let Some(manifests) = value.get("encryptedmanifests") {
        parse_manifests_into(&mut depot, manifests, true);
    }
    depot
}

/// Depots desde un KV con forma de seccion de depots: mapa de depots,
/// `{ depots { ... } }`, o manifests directos de un depot conocido
/// (depot_section de private beta, forma variable).
fn depots_from_kv(kv: &Kv, fallback_depot: Option<u32>) -> Vec<CmDepot> {
    if let Some(depots) = kv.get("depots") {
        return depots_from_kv(depots, fallback_depot);
    }
    if kv.get("manifests").is_some() || kv.get("encryptedmanifests").is_some() {
        return vec![parse_depot_obj(fallback_depot.unwrap_or(0), kv)];
    }
    let mut out = Vec::new();
    if let Some(entries) = kv.as_obj() {
        for (key, value) in entries {
            if let Ok(depot_id) = key.parse::<u32>() {
                out.push(parse_depot_obj(depot_id, value));
            }
        }
    }
    out
}

/// depot_section de private beta: KeyValues binario (o texto, segun la
/// app). Puro y testeable con fixtures de ambas formas.
pub fn parse_depot_section(
    data: &[u8],
    fallback_depot: Option<u32>,
) -> Result<Vec<CmDepot>, Error> {
    let looks_binary = data.first().map(|b| *b <= 8).unwrap_or(false);
    let kv = if looks_binary {
        parse_kv_binary(data).or_else(|_| {
            std::str::from_utf8(data)
                .map_err(|_| Error::Config("depot_section ilegible".into()))
                .and_then(parse_kv_text)
        })?
    } else {
        let text = std::str::from_utf8(data)
            .map_err(|_| Error::Config("depot_section no es texto ni binario KV".into()))?;
        parse_kv_text(text).or_else(|_| parse_kv_binary(data))?
    };
    let depots = depots_from_kv(&kv, fallback_depot);
    if depots.is_empty() {
        return Err(Error::Config(
            "depot_section de private beta sin depots reconocibles".into(),
        ));
    }
    Ok(depots)
}

fn merge_depots(app: &mut CmApp, depots: Vec<CmDepot>) {
    for depot in depots {
        match app.depots.iter_mut().find(|d| d.depot_id == depot.depot_id) {
            Some(existing) => {
                for manifest in depot.manifests {
                    existing.manifests.retain(|m| m.branch != manifest.branch);
                    existing.manifests.push(manifest);
                }
            }
            None => app.depots.push(depot),
        }
    }
}

/// Appinfo PICS (KeyValues texto) -> CmApp con branches, pwdrequired,
/// privatebranches y manifests cifrados en ambas formas de claves.
/// A diferencia del parseo de aurelia, los gid cifrados no se descartan.
pub fn parse_appinfo(app_id: u32, buffer: &[u8]) -> Result<CmApp, Error> {
    let text = std::str::from_utf8(buffer)
        .map_err(|_| Error::Config("appinfo PICS no es UTF-8".into()))?;
    let root = parse_kv_text(text)?;
    // El buffer es `"appinfo" { common {...} depots {...} }`: el valor
    // raiz ya es el objeto con common/depots.
    let app_name = root
        .get("common")
        .and_then(|common| common.str_field("name"))
        .map(|n| n.trim_matches('"').to_string())
        .filter(|n| !n.is_empty());
    let mut app = CmApp {
        app_id,
        app_name,
        depots: Vec::new(),
        branches: Vec::new(),
        private_branches: false,
        workshop_depot: None,
    };
    let Some(depots_kv) = root.get("depots") else {
        return Ok(app);
    };
    if let Some(entries) = depots_kv.as_obj() {
        for (key, value) in entries {
            if let Ok(depot_id) = key.parse::<u32>() {
                app.depots.push(parse_depot_obj(depot_id, value));
            } else if key.eq_ignore_ascii_case("branches") {
                if let Some(branches) = value.as_obj() {
                    for (name, branch_kv) in branches {
                        app.branches.push(CmBranch {
                            name: name.clone(),
                            pwd_required: branch_kv
                                .str_field("pwdrequired")
                                .map(|v| v != "0")
                                .unwrap_or(false),
                            build_id: branch_kv
                                .str_field("buildid")
                                .and_then(|v| v.parse().ok())
                                .unwrap_or(0),
                            description: branch_kv.str_field("description").map(|s| s.to_string()),
                        });
                    }
                }
            } else if key.eq_ignore_ascii_case("privatebranches") {
                app.private_branches = match value.as_str() {
                    Some(v) => v != "0",
                    None => true,
                };
            } else if key.eq_ignore_ascii_case("workshopdepot") {
                app.workshop_depot = value
                    .as_str()
                    .and_then(|v| v.trim().parse::<u32>().ok())
                    .filter(|id| *id != 0);
            }
        }
    }
    Ok(app)
}

/// Elige depot + manifest de la info PICS. Puro y testeado sin red.
/// - Con `depot_id`: ese depot, error si no existe o no tiene el branch.
/// - Sin `depot_id`: depots con manifest en el branch; si hay exactamente
///   uno se elige, si hay varios error listandolos.
/// - `manifest_id` pisa el gid del branch (descarga de version vieja).
/// Un manifest cifrado se devuelve tal cual (gid `None`): desbloquearlo
/// es del caller, que tiene la password; antes se descartaba aca y el
/// error de branch protegida era inalcanzable.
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
    if let Some(gid) = manifest_id {
        info.gid = Some(gid);
    }
    Ok((chosen_depot, info))
}

/// El manifest que sirve el CDN viene en un zip de una sola entrada.
pub use crate::manifest::unwrap_manifest_container;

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

/// Opciones de autenticación de la costura CM unica (depot y Workshop).
/// Sin `-username` la
/// sesión es anónima como siempre; con cuenta se intenta primero el
/// refresh token guardado y después contraseña (ver `auth`).
#[derive(Clone, Default)]
pub struct AuthOptions {
    pub username: Option<String>,
    pub remember_password: bool,
    pub no_mobile: bool,
    pub login_id: Option<u32>,
    pub sidecar: bool,
    /// Login por QR (sin username): begin/poll HTTP propio contra
    /// IAuthenticationService y logon CM con el refresh token obtenido.
    pub qr: bool,
    /// Recibe cada challenge URL (también al rotar) para mostrarla.
    /// Es un secreto efímero: solo canal de display, nunca logs/disco.
    pub on_qr_challenge: Option<Arc<dyn Fn(&str) + Send + Sync>>,
}

impl std::fmt::Debug for AuthOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthOptions")
            .field("username", &self.username)
            .field("remember_password", &self.remember_password)
            .field("no_mobile", &self.no_mobile)
            .field("login_id", &self.login_id)
            .field("sidecar", &self.sidecar)
            .field("qr", &self.qr)
            .field("on_qr_challenge", &self.on_qr_challenge.is_some())
            .finish()
    }
}

/// Renderiza la challenge URL como QR de terminal (half-blocks con
/// quiet zone). `None` si no se puede codificar.
pub fn render_qr_terminal(url: &str) -> Option<String> {
    let code = qrcode::QrCode::with_error_correction_level(url.as_bytes(), qrcode::EcLevel::M)
        .ok()?;
    let width = code.width();
    let colors = code.to_colors();
    let dark = |x: i32, y: i32| -> bool {
        if x < 0 || y < 0 || x as usize >= width || y as usize >= width {
            return false;
        }
        colors[y as usize * width + x as usize] == qrcode::Color::Dark
    };
    let quiet = 4i32;
    let mut out = String::new();
    let mut y = -quiet;
    while y < width as i32 + quiet {
        for x in -quiet..width as i32 + quiet {
            let top = dark(x, y);
            let bottom = dark(x, y + 1);
            out.push(match (top, bottom) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        out.push('\n');
        y += 2;
    }
    Some(out)
}

/// Deadline total de login (confirmación en app incluida). Override con
/// `DDM_LOGIN_TIMEOUT_SECS` (10..=1800).
fn login_deadline() -> Duration {
    std::env::var("DDM_LOGIN_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(|s| Duration::from_secs(s.clamp(10, 1800)))
        .unwrap_or(Duration::from_secs(300))
}

/// Login ID estable propio (distinto de 0) derivado del machine id, para
/// no pisar la sesión del cliente Steam del usuario. `-loginid` lo pisa.
fn derive_login_id(machine_id: &str) -> u32 {
    use sha1::Digest;
    let digest = sha1::Sha1::digest(machine_id.as_bytes());
    u32::from_le_bytes(digest[..4].try_into().unwrap()) | 1
}

/// Normaliza un `EResult` de la fase de auth a error nuestro. Ojo con la
/// trampa de aurelia: el rechazo en BeginAuth llega como
/// `Network(ApiError(EResult))`, no como `LoginError` (ver informe §8).
fn map_eresult(result: EResult) -> Error {
    match result {
        EResult::InvalidPassword
        | EResult::AccountNotFound
        | EResult::AccountDisabled
        | EResult::AccountLockedDown
        | EResult::AccountHasBeenDeleted => Error::Auth(format!(
            "usuario o contraseña incorrectos, o cuenta no disponible ({result:?}); \
             no se reintenta solo para no disparar el rate limit de Steam"
        )),
        EResult::RateLimitExceeded
        | EResult::AccountActivityLimitExceeded
        | EResult::LimitExceeded
        | EResult::AccountLimitExceeded
        | EResult::AccountLoginDeniedThrottle => Error::Auth(format!(
            "Steam limitó los intentos de login ({result:?}); esperá unos minutos \
             antes de reintentar"
        )),
        EResult::NeedCaptcha => Error::Auth(
            "Steam exige captcha (NeedCaptcha) y el login con contraseña no \
             puede responderlo (el protocolo no trae gid ni campo de \
             respuesta); esperá un rato, iniciá sesión por QR (-qr) o una \
             vez desde el cliente de Steam"
                .into(),
        ),
        EResult::AccountLoginDeniedNeedTwoFactor
        | EResult::InvalidLoginAuthCode
        | EResult::ExpiredLoginAuthCode
        | EResult::TwoFactorCodeMismatch
        | EResult::TwoFactorActivationCodeMismatch => Error::Auth(format!(
            "Steam Guard no se pudo completar ({result:?}); revisá el código \
             de la app/email y reintentá"
        )),
        EResult::LogonSessionReplaced | EResult::LoggedInElsewhere => Error::Auth(format!(
            "la sesión fue reemplazada por otro login ({result:?}); probá con \
             otro -loginid"
        )),
        EResult::Expired | EResult::Revoked | EResult::AccessDenied => Error::Auth(format!(
            "la sesión guardada ya no es válida ({result:?}); volvé a iniciar \
             sesión con contraseña"
        )),
        EResult::Banned | EResult::Suspended | EResult::IPBanned => Error::Auth(format!(
            "Steam restringió la cuenta o la IP para iniciar sesión ({result:?})"
        )),
        EResult::AccountLogonDenied
        | EResult::AccountLogonDeniedNoMail
        | EResult::AccountLogonDeniedVerifiedEmailRequired => Error::Auth(format!(
            "Steam denegó el login ({result:?}); puede requerir verificar el \
             email o autorizar este equipo desde el cliente de Steam"
        )),
        EResult::TryAnotherCM
        | EResult::ServiceUnavailable
        | EResult::NoConnection
        | EResult::Timeout
        | EResult::ConnectFailed => Error::Network(format!(
            "Steam no pudo atender el login ahora ({result:?}); reintentá en un rato"
        )),
        other => Error::Auth(format!("login rechazado por Steam ({other:?})")),
    }
}

fn map_login_error(error: LoginError) -> Error {
    match error {
        LoginError::InvalidCredentials => Error::Auth(
            "credenciales rechazadas por Steam (InvalidCredentials): usuario o \
             contraseña incorrectos, o token guardado revocado"
                .into(),
        ),
        LoginError::RateLimited => Error::Auth(
            "Steam limitó los intentos de login (RateLimited); esperá unos \
             minutos antes de reintentar"
                .into(),
        ),
        LoginError::SteamGuardRequired => Error::Auth(
            "Steam exige Steam Guard (SteamGuardRequired) y no se completó la \
             confirmación"
                .into(),
        ),
        LoginError::AccessToken(RefreshTokenError::Expired) => Error::Auth(
            "el refresh token guardado expiró; volvé a iniciar sesión con contraseña".into(),
        ),
        LoginError::AccessToken(_) => Error::Auth(
            "el refresh token guardado es inválido; volvé a iniciar sesión con contraseña".into(),
        ),
        LoginError::InvalidSteamId => {
            Error::Auth("Steam devolvió un SteamID inválido en el login".into())
        }
        LoginError::UnavailableAccount => {
            Error::Auth("la cuenta no está disponible para iniciar sesión".into())
        }
        LoginError::NoToken => {
            Error::Auth("Steam no devolvió token de sesión tras el login".into())
        }
        LoginError::InvalidPubKey(_) => {
            Error::Network("Steam devolvió una clave RSA inválida para la contraseña".into())
        }
        LoginError::Unknown(result) => map_eresult(result),
        // LoginError es #[non_exhaustive] en aurelia.
        _ => Error::Auth("login rechazado por Steam (error no clasificado)".into()),
    }
}

/// Normaliza cualquier error de conexión/login de aurelia. Los mensajes
/// de aurelia no contienen contraseña ni token; igual no se incluye el
/// Display crudo salvo en errores de red sin clasificar.
pub(crate) fn map_connection_error(error: ConnectionError) -> Error {
    match error {
        ConnectionError::Aborted => Error::Auth(
            "login cancelado (código Guard vacío, demasiados intentos o sin canal para pedirlo)"
                .into(),
        ),
        ConnectionError::UnsupportedConfirmationAction(methods) => {
            let kinds: Vec<&str> = methods.iter().map(|m| m.confirmation_type()).collect();
            Error::Auth(format!(
                "Steam pide una confirmación que esta vía no sabe responder: {}",
                if kinds.is_empty() {
                    "desconocida".to_string()
                } else {
                    kinds.join(", ")
                }
            ))
        }
        ConnectionError::LoginError(e) => map_login_error(e),
        ConnectionError::Network(NetworkError::ApiError(result)) => map_eresult(result),
        ConnectionError::Network(e) => Error::Network(format!("login CM: {e}")),
        _ => Error::Network("login CM: error de conexión no clasificado".into()),
    }
}

/// ¿El error es un rechazo de credenciales/token (vale borrar el token
/// guardado y caer a contraseña) y no un problema de red/rate-limit?
fn is_credential_rejection(error: &ConnectionError) -> bool {
    match error {
        ConnectionError::LoginError(LoginError::InvalidCredentials) => true,
        ConnectionError::LoginError(LoginError::AccessToken(_)) => true,
        ConnectionError::LoginError(LoginError::Unknown(result)) => matches!(
            result,
            EResult::InvalidPassword
                | EResult::Expired
                | EResult::Revoked
                | EResult::AccessDenied
                | EResult::AccountNotFound
        ),
        ConnectionError::Network(NetworkError::ApiError(result)) => matches!(
            result,
            EResult::InvalidPassword | EResult::Expired | EResult::Revoked | EResult::AccessDenied
        ),
        _ => false,
    }
}

/// Transporte WebSocket del CM tunelizado por proxy HTTP CONNECT,
/// devolviendo la conexión sin autenticar. El transporte por defecto de
/// aurelia ignora el proxy del entorno.
async fn unauth_via_proxy(
    server_list: &ServerList,
    userinfo: Option<&str>,
    proxy_hostport: &str,
) -> Result<UnAuthenticatedConnection, String> {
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
    UnAuthenticatedConnection::from_sender_receiver(sender, receiver)
        .await
        .map_err(|e| format!("from_sender_receiver: {e}"))
}

async fn connect_unauth_once(
    server_list: &ServerList,
    proxy: &Option<(Option<String>, String)>,
) -> Result<UnAuthenticatedConnection, String> {
    match proxy {
        Some((userinfo, hostport)) => {
            unauth_via_proxy(server_list, userinfo.as_deref(), hostport).await
        }
        None => UnAuthenticatedConnection::connect(server_list)
            .await
            .map_err(|e| e.to_string()),
    }
}

async fn discover_server_list(cancel: &CancelToken) -> Result<ServerList, Error> {
    check_cancel(cancel)?;
    timeout(STEP_TIMEOUT, ServerList::discover())
        .await
        .map_err(|_| Error::Network("descubrimiento de servidores CM: timeout".into()))?
        .map_err(|e| Error::Network(format!("descubrimiento de servidores CM: {e}")))
}

/// Conexión sin autenticar con retry de transporte rotando CM. Este es
/// el único retry permitido con cuenta: todavía no se mandó ninguna
/// credencial, así que no dispara rate limit de login.
async fn connect_unauthenticated(
    server_list: &ServerList,
    cancel: &CancelToken,
) -> Result<UnAuthenticatedConnection, Error> {
    let proxy = proxy_from_env();
    let mut last_err = String::new();
    for _attempt in 0..CONNECT_ATTEMPTS {
        check_cancel(cancel)?;
        match timeout(CONNECT_TIMEOUT, connect_unauth_once(server_list, &proxy)).await {
            Ok(Ok(unauth)) => return Ok(unauth),
            Ok(Err(e)) => last_err = e,
            Err(_) => last_err = "timeout esperando al CM".into(),
        }
    }
    Err(Error::Network(format!(
        "conexion CM fallo tras {CONNECT_ATTEMPTS} intentos rotando CM: {last_err}"
    )))
}

async fn connect_anonymous(cancel: &CancelToken) -> Result<Arc<Connection>, Error> {
    let server_list = discover_server_list(cancel).await?;
    let proxy = proxy_from_env();
    let mut last_err = String::new();
    // Anónimo: reintentar también el logon es seguro (sin credenciales).
    for _attempt in 0..CONNECT_ATTEMPTS {
        check_cancel(cancel)?;
        let fut = async {
            let unauth = connect_unauth_once(&server_list, &proxy).await?;
            unauth.anonymous().await.map_err(|e| e.to_string())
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

/// Corre un futuro de login con deadline total y cancelación cooperativa
/// (aurelia no acepta token de cancelación: cortar = dropear el futuro).
async fn with_cancel_deadline<F, T>(
    fut: F,
    cancel: &CancelToken,
    deadline: Duration,
) -> Result<T, Error>
where
    F: std::future::Future<Output = T>,
{
    let mut fut = Box::pin(fut);
    let sleep = tokio::time::sleep(deadline);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            biased;
            result = &mut fut => return Ok(result),
            _ = &mut sleep => {
                return Err(Error::Auth(format!(
                    "login no completado en {}s (confirmación en la app o código \
                     Guard pendientes); cancelado por deadline",
                    deadline.as_secs()
                )));
            }
            _ = tokio::time::sleep(Duration::from_millis(200)) => {
                check_cancel(cancel)?;
            }
        }
    }
}

/// Autenticación ya preparada fuera del runtime (la contraseña se pide
/// antes de entrar a tokio; el prompt nunca bloquea un worker).
enum PreparedAuth {
    Anonymous,
    Token {
        account: String,
        token_raw: String,
        store: SessionStore,
        machine_id: String,
        login_id: u32,
    },
    Password {
        account: String,
        password: Password,
        store: SessionStore,
        machine_id: String,
        login_id: u32,
        remember_password: bool,
        no_mobile: bool,
        sidecar: bool,
    },
    Qr {
        store: SessionStore,
        login_id: Option<u32>,
        remember_password: bool,
        on_qr_challenge: Option<Arc<dyn Fn(&str) + Send + Sync>>,
    },
}

impl PreparedAuth {
    fn via(&self) -> &'static str {
        match self {
            PreparedAuth::Anonymous => "anonymous",
            PreparedAuth::Token { .. } => "refresh_token",
            PreparedAuth::Password { .. } => "password",
            PreparedAuth::Qr { .. } => "qr",
        }
    }
    fn account(&self) -> Option<String> {
        match self {
            PreparedAuth::Anonymous => None,
            PreparedAuth::Token { account, .. } => Some(account.clone()),
            PreparedAuth::Password { account, .. } => Some(account.clone()),
            // La cuenta QR se conoce recién en el poll.
            PreparedAuth::Qr { .. } => None,
        }
    }
}

fn prepare_password(
    auth: &AuthOptions,
    account: &str,
    store: SessionStore,
    machine_id: String,
    login_id: u32,
    context: &str,
) -> Result<PreparedAuth, Error> {
    let plan = choose_auth_plan(
        false,
        env_password_present(),
        password_file_present(),
        auth.sidecar,
        tty_available(),
    );
    let password = match plan {
        AuthPlan::PasswordFromEnv | AuthPlan::PasswordFromFile => password_from_env_or_file()?
            .ok_or_else(|| {
                Error::Auth(
                    "no se pudo leer la contraseña de DDM_PASSWORD/DDM_PASSWORD_FILE".into(),
                )
            })?,
        AuthPlan::PasswordPrompt => prompt_password(account)?,
        AuthPlan::SidecarNeedsLogin => {
            return Err(Error::Auth(format!(
                "{context}en modo sidecar no hay prompt y no hay token guardado ni \
                 contraseña por DDM_PASSWORD/DDM_PASSWORD_FILE; iniciá sesión antes \
                 por CLI con -username {account} -remember-password"
            )));
        }
        AuthPlan::NoPasswordSource => {
            return Err(Error::Auth(format!(
                "{context}sin terminal para pedir la contraseña y sin \
                 DDM_PASSWORD/DDM_PASSWORD_FILE ni token guardado"
            )));
        }
        AuthPlan::RefreshToken => unreachable!("plan sin token"),
    };
    if password.is_empty() {
        return Err(Error::Auth("contraseña vacía; login cancelado".into()));
    }
    Ok(PreparedAuth::Password {
        account: account.to_string(),
        password,
        store,
        machine_id,
        login_id,
        remember_password: auth.remember_password,
        no_mobile: auth.no_mobile,
        sidecar: auth.sidecar,
    })
}

fn prepare_initial(auth: &AuthOptions) -> Result<PreparedAuth, Error> {
    if auth.qr {
        if auth.username.is_some() {
            return Err(Error::Config(
                "-qr no se combina con -username: la cuenta sale del escaneo".into(),
            ));
        }
        return Ok(PreparedAuth::Qr {
            store: SessionStore::from_env_or_default(),
            login_id: auth.login_id,
            remember_password: auth.remember_password,
            on_qr_challenge: auth.on_qr_challenge.clone(),
        });
    }
    let Some(account) = auth.username.as_deref().filter(|u| !u.trim().is_empty()) else {
        if auth.username.is_some() {
            return Err(Error::Config("-username no puede estar vacío".into()));
        }
        return Ok(PreparedAuth::Anonymous);
    };
    let store = SessionStore::from_env_or_default();
    let machine_id = store.ensure_machine_id(account)?;
    let login_id = auth
        .login_id
        .unwrap_or_else(|| derive_login_id(&machine_id));
    // Token guardado vigente: login sin contraseña ni Guard.
    if let Some(raw) = store.refresh_token(account)? {
        match RefreshToken::new(raw.clone()) {
            Ok(token) if !token.expired() => {
                return Ok(PreparedAuth::Token {
                    account: account.to_string(),
                    token_raw: raw,
                    store,
                    machine_id,
                    login_id,
                });
            }
            Ok(_) => {
                eprintln!("aviso: el refresh token guardado expiró; se pide contraseña.");
                let _ = store.set_refresh_token(account, None, None);
            }
            Err(_) => {
                eprintln!("aviso: el refresh token guardado es inválido; se pide contraseña.");
                let _ = store.set_refresh_token(account, None, None);
            }
        }
    }
    prepare_password(auth, account, store, machine_id, login_id, "")
}

enum AttemptError {
    /// Token guardado rechazado por Steam: borrarlo y caer a contraseña.
    TokenRejected(Error),
    Other(Error),
}

impl From<Error> for AttemptError {
    fn from(e: Error) -> Self {
        AttemptError::Other(e)
    }
}

/// Base del servicio de auth QR. Override `DDM_QR_AUTH_BASE` solo para
/// fixture loopback en tests; en producción es api.steampowered.com.
fn qr_auth_base() -> Result<String, Error> {
    match std::env::var("DDM_QR_AUTH_BASE") {
        Ok(v) if !v.trim().is_empty() => {
            let v = v.trim().trim_end_matches('/').to_string();
            let loopback = v.starts_with("http://127.0.0.1")
                || v.starts_with("http://localhost")
                || v.starts_with("http://[::1]");
            if v.starts_with("https://") || loopback {
                Ok(v)
            } else {
                Err(Error::Config(
                    "DDM_QR_AUTH_BASE debe ser https o http loopback".into(),
                ))
            }
        }
        _ => Ok("https://api.steampowered.com".into()),
    }
}

fn qr_http_client() -> Result<reqwest::Client, Error> {
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent("DepotDownloaderMod");
    if let Some((userinfo, hostport)) = proxy_from_env() {
        let url = match userinfo {
            Some(u) => format!("http://{u}@{hostport}"),
            None => format!("http://{hostport}"),
        };
        if let Ok(proxy) = reqwest::Proxy::https(url) {
            builder = builder.proxy(proxy);
        }
    }
    builder
        .build()
        .map_err(|e| Error::Network(format!("cliente HTTP QR: {e}")))
}

/// POST protobuf a IAuthenticationService: form
/// `input_protobuf_encoded` base64, respuesta protobuf binaria y
/// EResult en el header `x-eresult` (verificado en vivo 2027-01-01:
/// BeginAuthSessionViaQR responde 200/eresult 1 con challenge s.team).
async fn qr_post<Req, Resp>(client: &reqwest::Client, base: &str, method: &str, req: &Req) -> Result<Resp, Error>
where
    Req: steam_vent_proto::protobuf::Message,
    Resp: steam_vent_proto::protobuf::Message,
{
    let encoded = base64::engine::general_purpose::STANDARD.encode(
        req.write_to_bytes()
            .map_err(|e| Error::Network(format!("serializar {method}: {e}")))?,
    );
    // Sin feature `form` de reqwest: cuerpo urlencoded a mano
    // (base64 solo necesita escapar +, / y =).
    let body = format!(
        "input_protobuf_encoded={}",
        encoded.replace('+', "%2B").replace('/', "%2F").replace('=', "%3D")
    );
    let resp = client
        .post(format!("{base}/IAuthenticationService/{method}/v1/"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .map_err(|e| Error::Network(format!("{method}: {e}")))?;
    let status = resp.status();
    let eresult = resp
        .headers()
        .get("x-eresult")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<i32>().ok());
    let body = resp
        .bytes()
        .await
        .map_err(|e| Error::Network(format!("{method}: leer respuesta: {e}")))?;
    if body.len() > 1024 * 1024 {
        return Err(Error::Network(format!("{method}: respuesta demasiado grande")));
    }
    match eresult {
        Some(1) => {}
        Some(code) => {
            return Err(match EResult::try_from(code) {
                Ok(result) => map_eresult(result),
                Err(_) => Error::Auth(format!("{method} rechazado por Steam (EResult {code})")),
            });
        }
        None if !status.is_success() => {
            return Err(Error::Network(format!(
                "{method}: HTTP {} sin x-eresult",
                status.as_u16()
            )));
        }
        None => {}
    }
    Resp::parse_from_bytes(&body)
        .map_err(|e| Error::Network(format!("{method}: respuesta protobuf inválida: {e}")))
}

fn valid_challenge_url(url: &str) -> bool {
    if url.len() > 512 || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or("");
    host == "s.team" || host.ends_with(".steampowered.com") || host == "steampowered.com"
}

struct QrTokens {
    account: String,
    refresh_token: String,
    guard_data: Option<String>,
}

/// Begin + poll QR hasta que el teléfono confirma. Un solo begin por
/// corrida (sin reintentos que disparen rate limit); el poll respeta
/// el interval de Steam, rota challenge/client_id y cancela con el
/// token o al vencer el deadline de login.
async fn qr_begin_poll(
    on_challenge: Option<&Arc<dyn Fn(&str) + Send + Sync>>,
    cancel: &CancelToken,
) -> Result<QrTokens, Error> {
    let base = qr_auth_base()?;
    let client = qr_http_client()?;
    let mut device = CAuthentication_DeviceDetails::new();
    device.device_friendly_name = Some("DepotDownloaderMod".into());
    device.platform_type = Some(steam_vent_proto::protobuf::EnumOrUnknown::new(
        EAuthTokenPlatformType::k_EAuthTokenPlatformType_SteamClient,
    ));
    let mut begin = CAuthentication_BeginAuthSessionViaQR_Request::new();
    begin.device_friendly_name = Some("DepotDownloaderMod".into());
    begin.platform_type = Some(steam_vent_proto::protobuf::EnumOrUnknown::new(
        EAuthTokenPlatformType::k_EAuthTokenPlatformType_SteamClient,
    ));
    begin.device_details = steam_vent_proto::protobuf::MessageField::some(device);
    begin.website_id = Some("Client".into());
    check_cancel(cancel)?;
    let begin_resp: CAuthentication_BeginAuthSessionViaQR_Response =
        qr_post(&client, &base, "BeginAuthSessionViaQR", &begin).await?;
    let mut client_id = begin_resp
        .client_id
        .ok_or_else(|| Error::Auth("BeginAuthSessionViaQR sin client_id".into()))?;
    let request_id = begin_resp
        .request_id
        .clone()
        .ok_or_else(|| Error::Auth("BeginAuthSessionViaQR sin request_id".into()))?;
    let interval = Duration::from_secs_f32(begin_resp.interval.unwrap_or(5.0).clamp(1.0, 30.0));
    let mut challenge = begin_resp.challenge_url.clone().unwrap_or_default();
    if !valid_challenge_url(&challenge) {
        return Err(Error::Auth(
            "BeginAuthSessionViaQR devolvió una challenge URL no válida".into(),
        ));
    }
    if let Some(cb) = on_challenge {
        cb(&challenge);
    }
    let deadline = std::time::Instant::now() + login_deadline();
    loop {
        check_cancel(cancel)?;
        if std::time::Instant::now() >= deadline {
            return Err(Error::Auth(
                "login QR no completado en el plazo; el código expiró, reintentá".into(),
            ));
        }
        tokio::time::sleep(interval).await;
        check_cancel(cancel)?;
        let mut poll = CAuthentication_PollAuthSessionStatus_Request::new();
        poll.client_id = Some(client_id);
        poll.request_id = Some(request_id.clone());
        let resp: CAuthentication_PollAuthSessionStatus_Response =
            qr_post(&client, &base, "PollAuthSessionStatus", &poll).await?;
        if let Some(url) = resp.agreement_session_url.as_deref().filter(|u| !u.is_empty()) {
            let _ = url;
            return Err(Error::Auth(
                "Steam pide aceptar un acuerdo en el navegador para completar el login QR".into(),
            ));
        }
        if let (Some(token), Some(account)) = (
            resp.refresh_token.as_deref().filter(|t| !t.is_empty()),
            resp.account_name.as_deref().filter(|a| !a.is_empty()),
        ) {
            return Ok(QrTokens {
                account: account.to_string(),
                refresh_token: token.to_string(),
                guard_data: resp.new_guard_data.clone().filter(|g| !g.is_empty()),
            });
        }
        if let Some(new_id) = resp.new_client_id {
            client_id = new_id;
        }
        if let Some(new_url) = resp.new_challenge_url.as_deref().filter(|u| !u.is_empty()) {
            if !valid_challenge_url(new_url) {
                return Err(Error::Auth(
                    "PollAuthSessionStatus devolvió una challenge URL no válida".into(),
                ));
            }
            if new_url != challenge {
                challenge = new_url.to_string();
                if let Some(cb) = on_challenge {
                    cb(&challenge);
                }
            }
        }
    }
}

async fn login_prepared(
    prepared: &PreparedAuth,
    cancel: &CancelToken,
) -> Result<(Arc<Connection>, Option<String>), AttemptError> {
    match prepared {
        PreparedAuth::Anonymous => Ok((connect_anonymous(cancel).await?, None)),
        PreparedAuth::Token {
            token_raw,
            login_id,
            ..
        } => {
            let token = RefreshToken::new(token_raw.clone()).map_err(|_| {
                AttemptError::TokenRejected(Error::Auth(
                    "el refresh token guardado es inválido".into(),
                ))
            })?;
            let server_list = discover_server_list(cancel).await?;
            let unauth = connect_unauthenticated(&server_list, cancel).await?;
            check_cancel(cancel)?;
            // Un solo intento de logon con token; sin retry de credenciales.
            let result = with_cancel_deadline(
                unauth.login_with_refresh_token_and_logon_id(&token, *login_id),
                cancel,
                login_deadline(),
            )
            .await?;
            match result {
                Ok(conn) => Ok((Arc::new(conn), None)),
                Err(e) if is_credential_rejection(&e) => {
                    Err(AttemptError::TokenRejected(map_connection_error(e)))
                }
                Err(e) => Err(AttemptError::Other(map_connection_error(e))),
            }
        }
        PreparedAuth::Password {
            account,
            password,
            store,
            machine_id,
            login_id,
            remember_password,
            no_mobile,
            sidecar,
        } => {
            let server_list = discover_server_list(cancel).await?;
            let unauth = connect_unauthenticated(&server_list, cancel).await?;
            check_cancel(cancel)?;
            let mut client_info = ClientInfo::new("DepotDownloaderMod".to_string());
            client_info.machine_id = MachineId::new(&format!("{account}:{machine_id}"));
            let guard_store = SessionGuardStore {
                store: store.clone(),
            };
            let handler = SteamGuardHandler::new(*no_mobile, *sidecar);
            // BeginAuth se manda una sola vez: reintentar credenciales
            // dispara rate limit/captcha. Solo el transporte reintentó.
            let result = with_cancel_deadline(
                unauth.login_with_logon_id(
                    account,
                    password.as_str(),
                    guard_store,
                    handler,
                    &client_info,
                    *login_id,
                ),
                cancel,
                login_deadline(),
            )
            .await?;
            let conn = result.map_err(|e| AttemptError::Other(map_connection_error(e)))?;
            if *remember_password {
                let steam_id = conn.steam_id().steam64();
                if let Err(e) = store.set_refresh_token(
                    account,
                    Some(conn.refresh_token().token().to_string()),
                    Some(steam_id),
                ) {
                    eprintln!("aviso: login ok pero no se pudo guardar el refresh token: {e}");
                }
            }
            // Sin -remember-password no se persiste el refresh token;
            // el guard_data ya lo guardó SessionGuardStore durante el login.
            Ok((Arc::new(conn), None))
        }
        PreparedAuth::Qr {
            store,
            login_id,
            remember_password,
            on_qr_challenge,
        } => {
            let tokens = qr_begin_poll(on_qr_challenge.as_ref(), cancel).await?;
            let account = tokens.account.clone();
            let token = RefreshToken::new(tokens.refresh_token.clone()).map_err(|_| {
                AttemptError::Other(Error::Auth(
                    "el refresh token del login QR es inválido".into(),
                ))
            })?;
            let machine_id = store.ensure_machine_id(&account)?;
            let login_id = login_id.unwrap_or_else(|| derive_login_id(&machine_id));
            let server_list = discover_server_list(cancel).await?;
            let unauth = connect_unauthenticated(&server_list, cancel).await?;
            check_cancel(cancel)?;
            let result = with_cancel_deadline(
                unauth.login_with_refresh_token_and_logon_id(&token, login_id),
                cancel,
                login_deadline(),
            )
            .await?;
            let conn = result.map_err(|e| AttemptError::Other(map_connection_error(e)))?;
            if *remember_password {
                let steam_id = conn.steam_id().steam64();
                if let Err(e) = store.set_refresh_token(
                    &account,
                    Some(conn.refresh_token().token().to_string()),
                    Some(steam_id),
                ) {
                    eprintln!("aviso: login QR ok pero no se pudo guardar el refresh token: {e}");
                }
                if let Some(guard) = &tokens.guard_data {
                    let _ = store.set_guard_data(&account, guard.clone());
                }
            }
            Ok((Arc::new(conn), Some(account)))
        }
    }
}

/// Sesion CM ya establecida: la unica costura entre "como se entra"
/// (anonimo o con cuenta) y "que se resuelve" (depot normal, branch
/// protegida, Workshop). Todo el resto del modulo trabaja sobre
/// `Session` y no sabe ni le importa como se obtuvo la conexion; lo
/// unico que cambia con cuenta es `account` (y lo que Steam entrega
/// segun licencia: depot key, request code, UGC details).
struct Session {
    connection: Arc<Connection>,
    account: Option<String>,
    steam_id: Option<u64>,
    via: &'static str,
}

impl Session {
    fn authenticated(&self) -> bool {
        self.account.is_some()
    }
}

async fn connect_session(
    prepared: &PreparedAuth,
    cancel: &CancelToken,
) -> Result<Session, AttemptError> {
    let (connection, learned_account) = login_prepared(prepared, cancel).await?;
    let steam_id = connection.steam_id().steam64();
    Ok(Session {
        connection,
        account: learned_account.or_else(|| prepared.account()),
        steam_id: (steam_id != 0).then_some(steam_id),
        via: prepared.via(),
    })
}

async fn cdn_for(session: &Session, cancel: &CancelToken) -> Result<CDNClient, Error> {
    check_cancel(cancel)?;
    timeout(
        STEP_TIMEOUT,
        CDNClient::discover(session.connection.clone()),
    )
    .await
    .map_err(|_| Error::Network("descubrimiento CDN: timeout".into()))?
    .map_err(|e| Error::Network(format!("descubrimiento CDN: {e}")))
}

/// PICS propio compartido (depot normal, branch protegida y Workshop):
/// access token + product info, parseado con nuestro KV para conservar
/// `encryptedmanifests`, branches `pwdrequired`/`privatebranches` y
/// `workshopdepot`, que el parser de aurelia-cdn descarta. Devuelve
/// tambien el access token (lo exige private beta). Secreto: no loguear.
async fn pics_app(connection: &Connection, app_id: u32) -> Result<(CmApp, u64), Error> {
    let tokens: CMsgClientPICSAccessTokenResponse = timeout(
        PICS_TIMEOUT,
        connection.job(CMsgClientPICSAccessTokenRequest {
            appids: vec![app_id],
            ..Default::default()
        }),
    )
    .await
    .map_err(|_| Error::Network("PICS access token: timeout".into()))?
    .map_err(|e| Error::Network(format!("PICS access token app {app_id}: {e}")))?;
    let access_token = tokens
        .app_access_tokens
        .iter()
        .find(|t| t.appid == Some(app_id))
        .and_then(|t| t.access_token)
        .unwrap_or(0);
    let product_info: CMsgClientPICSProductInfoResponse = timeout(
        PICS_TIMEOUT,
        connection.job(CMsgClientPICSProductInfoRequest {
            apps: vec![PicsAppInfoRequest {
                appid: Some(app_id),
                access_token: Some(access_token),
                ..Default::default()
            }],
            meta_data_only: Some(false),
            ..Default::default()
        }),
    )
    .await
    .map_err(|_| Error::Network("PICS product info: timeout".into()))?
    .map_err(|e| Error::Network(format!("PICS app {app_id}: {e}")))?;
    let buffer = product_info
        .apps
        .into_iter()
        .find(|a| a.appid == Some(app_id))
        .and_then(|a| a.buffer)
        .ok_or_else(|| Error::Config(format!("PICS no devolvio la app {app_id}")))?;
    Ok((parse_appinfo(app_id, &buffer)?, access_token))
}

async fn unlock_branch(
    connection: &Connection,
    app_id: u32,
    branch: &str,
    password: &mut Option<BranchPassword>,
    allow_prompt: bool,
) -> Result<UnlockedBranch, Error> {
    let password = match password.take() {
        Some(p) => p,
        None if allow_prompt => prompt_branch_password(branch).ok_or_else(|| {
            Error::NotImplemented(format!(
                "branch '{branch}' protegido con password: pasa DDM_BRANCH_PASSWORD \
                 o DDM_BRANCH_PASSWORD_FILE"
            ))
        })?,
        None => {
            return Err(Error::NotImplemented(format!(
                "branch '{branch}' protegido con password: pasa DDM_BRANCH_PASSWORD, \
                 DDM_BRANCH_PASSWORD_FILE o corre con terminal para el prompt sin eco"
            )))
        }
    };
    let response: CMsgClientCheckAppBetaPasswordResponse = timeout(
        STEP_TIMEOUT,
        connection.job(check_app_beta_password_request(app_id, &password)),
    )
    .await
    .map_err(|_| Error::Network("CheckAppBetaPassword: timeout".into()))?
    .map_err(|e| Error::Network(format!("CheckAppBetaPassword: {e}")))?;
    drop(password);
    let mut unlocked = unlocked_from_response(&response)?;
    let names: Vec<String> = unlocked.iter().map(|u| u.name.clone()).collect();
    match unlocked.iter().position(|u| u.name == branch) {
        Some(pos) => Ok(unlocked.swap_remove(pos)),
        None => Err(Error::Config(format!(
            "la password no desbloquea la branch '{branch}' (desbloquea: {})",
            if names.is_empty() {
                "ninguna".to_string()
            } else {
                names.join(", ")
            }
        ))),
    }
}

struct DepotRequest {
    app_id: u32,
    app_name: Option<String>,
    depot_id: u32,
    branch: String,
    gid: u64,
    /// Key provista por el usuario (-depotkeys / entorno): manda sobre CM.
    provided_key: Option<[u8; 32]>,
    /// Camino Workshop: key obligatoria y rechazos de licencia con los
    /// substrings que BlueStar clasifica (ver `workshop.rs`).
    workshop: bool,
    /// Branch protegida ya desbloqueada: el request code lleva
    /// `app_branch`/`branch_password_hash`.
    unlocked: Option<UnlockedBranch>,
}

/// Tramo final compartido (depot normal, branch protegida y depot de
/// Workshop, sobre la misma sesion): depot key, manifest request code,
/// servidores CDN y manifest parseado.
async fn finish_depot(
    session: &Session,
    cdn: &CDNClient,
    req: DepotRequest,
    cancel: &CancelToken,
) -> Result<ResolvedDepot, Error> {
    let DepotRequest {
        app_id,
        app_name,
        depot_id,
        branch,
        gid,
        provided_key,
        workshop,
        unlocked,
    } = req;

    check_cancel(cancel)?;
    let depot_key = match provided_key {
        Some(key) => Some(key),
        None => {
            let fetched = timeout(STEP_TIMEOUT, cdn.get_depot_decryption_key(app_id, depot_id))
                .await
                .map_err(|_| Error::Network("depot key: timeout".into()))?;
            match fetched {
                Ok(Some(key)) => Some(key),
                Ok(None) if workshop => {
                    return Err(crate::workshop::depot_key_denied(depot_id, app_id, None));
                }
                Ok(None) => None,
                Err(e) => {
                    let detail = e.to_string();
                    if workshop && crate::workshop::is_license_denial(&detail) {
                        return Err(crate::workshop::depot_key_denied(
                            depot_id,
                            app_id,
                            Some(&detail),
                        ));
                    }
                    return Err(Error::Network(format!(
                        "depot key depot {depot_id}: {detail}"
                    )));
                }
            }
        }
    };

    check_cancel(cancel)?;
    let request_code = {
        let fetched = timeout(
            STEP_TIMEOUT,
            session
                .connection
                .service_method(manifest_request_code_request(
                    app_id,
                    depot_id,
                    gid,
                    &branch,
                    unlocked.as_ref(),
                )),
        )
        .await
        .map_err(|_| Error::Network("manifest request code: timeout".into()))?;
        match fetched {
            Ok(resp) => match resp.manifest_request_code {
                Some(code) if code != 0 => code,
                Some(code) if !workshop => code,
                _ if workshop => {
                    return Err(crate::workshop::manifest_code_denied(
                        depot_id, app_id, gid, None,
                    ));
                }
                _ => return Err(Error::Network("manifest request code vacio".into())),
            },
            Err(e) => {
                let detail = e.to_string();
                if workshop && crate::workshop::is_license_denial(&detail) {
                    return Err(crate::workshop::manifest_code_denied(
                        depot_id,
                        app_id,
                        gid,
                        Some(&detail),
                    ));
                }
                return Err(Error::Network(format!("manifest request code: {detail}")));
            }
        }
    };
    drop(unlocked);

    check_cancel(cancel)?;
    let cell_id = session.connection.cell_id();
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

    // Manifest bytes por cuenta propia y parse con nuestro parser. La URL
    // lleva el request code: nunca loguearla.
    check_cancel(cancel)?;
    let client = reqwest::Client::builder()
        .timeout(STEP_TIMEOUT)
        .build()
        .map_err(|e| Error::Network(format!("cliente HTTP manifest: {}", e.without_url())))?;
    let mut manifest = None;
    let mut last_err = String::new();
    let mut denied_status: Option<u16> = None;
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
                                if magic == crate::manifest::MAGIC_END
                                    || magic == crate::manifest::MAGIC_END_LEGACY
                                {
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
            Ok(resp) => {
                let status = resp.status().as_u16();
                if status == 401 || status == 403 {
                    denied_status = Some(status);
                }
                last_err = format!("manifest HTTP {status}");
            }
            Err(e) => last_err = format!("manifest GET: {}", e.without_url()),
        }
    }
    let mut manifest = match manifest {
        Some(m) => m,
        None => {
            if workshop {
                if let Some(status) = denied_status {
                    return Err(crate::workshop::manifest_http_denied(
                        depot_id, app_id, gid, status,
                    ));
                }
                if last_err.contains("HTTP 404") {
                    return Err(Error::Network(format!(
                        "no se pudo bajar el manifest {gid} del depot {depot_id} de la app {app_id}: HTTP 404. Si el id era un handle UGC legacy, en sesion anonima no se puede resolver por -ugc: usa -pubfile con el PublishedFileId del item."
                    )));
                }
            }
            return Err(Error::Network(format!(
                "no se pudo bajar el manifest {gid}: {last_err}"
            )));
        }
    };
    if manifest.depot_id == 0 {
        manifest.depot_id = depot_id;
    }
    if manifest.gid == 0 {
        manifest.gid = gid;
    }

    Ok(ResolvedDepot {
        account: session.account.clone(),
        app_id,
        app_name,
        depot_id,
        branch,
        gid,
        manifest,
        depot_key,
        cdn_bases,
        cdn_auth_token,
    })
}

/// Depot normal o de branch protegida sobre una sesion ya establecida:
/// PICS propio, desbloqueo si aplica, descifrado del gid y tramo final
/// compartido (`finish_depot`).
#[allow(clippy::too_many_arguments)]
async fn resolve_depot_async(
    session: &Session,
    app_id: u32,
    depot_id: Option<u32>,
    branch: &str,
    manifest_id: Option<u64>,
    cancel: &CancelToken,
    password: &mut Option<BranchPassword>,
    allow_prompt: bool,
) -> Result<ResolvedDepot, Error> {
    let connection = &session.connection;
    let cdn = cdn_for(session, cancel).await?;

    check_cancel(cancel)?;
    let (mut app, access_token) = pics_app(connection, app_id).await?;

    // Branch visible cifrada, branch con pwdrequired, o branch oculta
    // (private beta): los tres caminos pasan por CheckAppBetaPassword.
    let mut unlocked: Option<UnlockedBranch> = None;
    let selection = select_depot_manifest(&app, depot_id, branch, manifest_id);
    let (depot_id, mut info) = match selection {
        Ok((depot, info)) => {
            if info.encrypted || app.branch_pwd_required(branch) {
                check_cancel(cancel)?;
                unlocked =
                    Some(unlock_branch(connection, app_id, branch, password, allow_prompt).await?);
            }
            (depot, info)
        }
        Err(e) => {
            if !(app.private_branches || password.is_some()) {
                return Err(e);
            }
            check_cancel(cancel)?;
            let branch_unlocked =
                unlock_branch(connection, app_id, branch, password, allow_prompt).await?;
            let response: CMsgClientPICSPrivateBetaResponse = timeout(
                STEP_TIMEOUT,
                connection.job(private_beta_request(
                    app_id,
                    access_token,
                    branch,
                    &branch_unlocked,
                )),
            )
            .await
            .map_err(|_| Error::Network("PICS private beta: timeout".into()))?
            .map_err(|e| Error::Network(format!("PICS private beta: {e}")))?;
            let eresult = response.eresult.unwrap_or(0);
            if eresult != 1 {
                return Err(Error::Config(format!(
                    "private beta '{branch}' denegada (eresult {eresult}); \
                     puede exigir sesion con cuenta"
                )));
            }
            let depot_section = response.depot_section.ok_or_else(|| {
                Error::Config("private beta sin depot_section en la respuesta".into())
            })?;
            merge_depots(&mut app, parse_depot_section(&depot_section, depot_id)?);
            unlocked = Some(branch_unlocked);
            select_depot_manifest(&app, depot_id, branch, manifest_id)?
        }
    };

    // Descifrar gid/size/download cifrados con el hash de la branch.
    if info.encrypted {
        let branch_unlocked = unlocked.as_ref().ok_or_else(|| {
            Error::NotImplemented(format!(
                "branch '{branch}' protegido con password: pasa DDM_BRANCH_PASSWORD \
                 o DDM_BRANCH_PASSWORD_FILE"
            ))
        })?;
        if info.gid.is_none() {
            let block = info.encrypted_gid.ok_or_else(|| {
                Error::Config(format!(
                    "branch '{branch}' cifrada sin encrypted_gid_2 reconocible"
                ))
            })?;
            info.gid = Some(decrypt_encrypted_value(
                &block,
                &branch_unlocked.password_hash,
            )?);
        }
        if info.size == 0 {
            if let Some(block) = info.encrypted_size {
                info.size = decrypt_encrypted_value(&block, &branch_unlocked.password_hash)?;
            }
        }
        if info.download == 0 {
            if let Some(block) = info.encrypted_download {
                info.download = decrypt_encrypted_value(&block, &branch_unlocked.password_hash)?;
            }
        }
    }
    let gid = info
        .gid
        .ok_or_else(|| Error::Config(format!("branch '{branch}' sin gid en PICS")))?;

    finish_depot(
        session,
        &cdn,
        DepotRequest {
            app_id,
            app_name: app.app_name,
            depot_id,
            branch: info.branch,
            gid,
            provided_key: None,
            workshop: false,
            unlocked,
        },
        cancel,
    )
    .await
}

/// Resultado de resolver un item de Workshop: o el archivo legacy listo
/// para bajar por HTTPS, o el depot moderno resuelto para el motor.
pub enum WorkshopResolution {
    Legacy {
        app_id: u32,
        item_id: u64,
        filename: String,
        file_size: u64,
        /// Puede traer token: no loguear.
        file_url: String,
    },
    Depot(ResolvedDepot),
}

impl std::fmt::Debug for WorkshopResolution {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WorkshopResolution::Legacy {
                app_id,
                item_id,
                filename,
                file_size,
                ..
            } => f
                .debug_struct("Legacy")
                .field("app_id", app_id)
                .field("item_id", item_id)
                .field("filename", filename)
                .field("file_size", file_size)
                .field("file_url_present", &true)
                .finish(),
            WorkshopResolution::Depot(d) => f.debug_tuple("Depot").field(d).finish(),
        }
    }
}

/// `PublishedFile.GetDetails#1` sobre la sesion (service method generico
/// de aurelia + mensaje proto). Convierte a tipos propios al instante.
async fn published_file_details(
    session: &Session,
    app_id: Option<u32>,
    pubfile_id: u64,
    cancel: &CancelToken,
) -> Result<crate::workshop::WorkshopDetails, Error> {
    check_cancel(cancel)?;
    let response = timeout(
        STEP_TIMEOUT,
        session.connection.service_method(
            steam_vent_proto::steammessages_publishedfile_steamclient::CPublishedFile_GetDetails_Request {
                publishedfileids: vec![pubfile_id],
                appid: app_id,
                includechildren: Some(true),
                ..Default::default()
            },
        ),
    )
    .await
    .map_err(|_| Error::Network("PublishedFile.GetDetails: timeout".into()))?
    .map_err(|e| Error::Network(format!("PublishedFile.GetDetails: {e}")))?;
    let details = response
        .publishedfiledetails
        .into_iter()
        .next()
        .ok_or_else(|| {
            Error::Network(format!(
                "PublishedFile.GetDetails no devolvio el item {pubfile_id}"
            ))
        })?;
    Ok(crate::workshop::WorkshopDetails {
        published_file_id: details.publishedfileid.unwrap_or(pubfile_id),
        result: details.result.unwrap_or(0),
        creator_app_id: details.creator_appid,
        consumer_app_id: details.consumer_appid,
        filename: details.filename,
        file_size: details.file_size.unwrap_or(0),
        file_url: details.file_url,
        hcontent_file: details.hcontent_file.unwrap_or(0),
        title: details.title,
        num_children: details.num_children.unwrap_or(0),
    })
}

/// UGC details (UFS) sobre la sesion autenticada: es el llamado que
/// resuelve el legacy de `-ugc` con cuenta. En anonimo no se consulta
/// (paridad con el clasico; en vivo Steam no entrega la URL y la consulta
/// queda sin respuesta util). Cualquier rechazo devuelve `None` y el
/// caller cae al camino depot tratando el id como manifest gid.
async fn ugc_details(
    session: &Session,
    ugc_id: u64,
    cancel: &CancelToken,
) -> Option<(Option<u32>, String, u64, String)> {
    if check_cancel(cancel).is_err() {
        return None;
    }
    let response: Result<
        steam_vent_proto::steammessages_clientserver_ufs::CMsgClientUFSGetUGCDetailsResponse,
        _,
    > = timeout(
        Duration::from_secs(15),
        session.connection.job(
            steam_vent_proto::steammessages_clientserver_ufs::CMsgClientUFSGetUGCDetails {
                hcontent: Some(ugc_id),
                ..Default::default()
            },
        ),
    )
    .await
    .ok()?;
    let response = response.ok()?;
    if response.eresult.unwrap_or(0) != 1 {
        return None;
    }
    let url = response.url.filter(|u| !u.trim().is_empty())?;
    let filename = crate::workshop::sanitize_filename(response.filename.as_deref(), ugc_id);
    let file_size = response.file_size.unwrap_or(0) as u64;
    Some((response.app_id, filename, file_size, url))
}

/// Camino depot de Workshop: depot efectivo (override `-depot`, o
/// `workshopdepot` del PICS propio compartido, o el app_id), key
/// provista o de CM, y el tramo final compartido.
#[allow(clippy::too_many_arguments)]
async fn resolve_workshop_depot(
    session: &Session,
    app_id: u32,
    gid: u64,
    depot_override: Option<u32>,
    provided_keys: &[(u32, [u8; 32])],
    provided_key: Option<[u8; 32]>,
    cancel: &CancelToken,
) -> Result<WorkshopResolution, Error> {
    let depot_id = match depot_override {
        Some(id) => id,
        // PICS propio compartido. Si la app no declara workshopdepot,
        // default del clasico: el app_id como depot. Si PICS falla, no
        // se traga en silencio: se avisa con el error y se cae al mismo
        // default (con key provista puede alcanzar); si el fallo es la
        // cancelacion, se propaga como cancelado.
        None => match pics_app(&session.connection, app_id).await {
            Ok((app, _access_token)) => app.workshop_depot.unwrap_or(app_id),
            Err(e) => {
                check_cancel(cancel)?;
                eprintln!(
                    "aviso: PICS de la app {app_id} fallo ({e}); se usa el app_id \
                     como depot de workshop"
                );
                app_id
            }
        },
    };
    let provided_key = provided_key
        .or_else(|| crate::workshop::pick_provided_key(provided_keys, depot_id, app_id));
    let cdn = cdn_for(session, cancel).await?;
    let resolved = finish_depot(
        session,
        &cdn,
        DepotRequest {
            app_id,
            app_name: None,
            depot_id,
            branch: "workshop".into(),
            gid,
            provided_key,
            workshop: true,
            unlocked: None,
        },
        cancel,
    )
    .await?;
    Ok(WorkshopResolution::Depot(resolved))
}

#[allow(clippy::too_many_arguments)]
async fn resolve_workshop_async(
    session: &Session,
    app_id: Option<u32>,
    pubfile: Option<u64>,
    ugc: Option<u64>,
    depot_override: Option<u32>,
    provided_keys: &[(u32, [u8; 32])],
    provided_key: Option<[u8; 32]>,
    cancel: &CancelToken,
) -> Result<WorkshopResolution, Error> {
    // -pubfile tiene precedencia sobre -ugc (paridad con el clasico).
    if let Some(pubfile_id) = pubfile {
        let details = published_file_details(session, app_id, pubfile_id, cancel).await?;
        return match crate::workshop::plan_from_details(&details, app_id)? {
            crate::workshop::WorkshopPlan::Legacy {
                app_id,
                filename,
                file_size,
                file_url,
            } => Ok(WorkshopResolution::Legacy {
                app_id,
                item_id: pubfile_id,
                filename,
                file_size,
                file_url,
            }),
            crate::workshop::WorkshopPlan::Depot { app_id, gid } => {
                resolve_workshop_depot(
                    session,
                    app_id,
                    gid,
                    depot_override,
                    provided_keys,
                    provided_key,
                    cancel,
                )
                .await
            }
        };
    }
    let ugc_id = ugc.ok_or_else(|| Error::Config("falta -pubfile o -ugc".into()))?;
    // UGC details solo con sesion autenticada (paridad con el clasico):
    // verificado en vivo 2026-12-30 que en anonimo Steam no entrega la
    // URL (la consulta queda sin respuesta util), asi que en anonimo se
    // va directo al camino depot sin pagar el timeout. Con cuenta, si
    // UGC details no entrega URL se cae al mismo camino depot.
    if session.authenticated() {
        if let Some((ugc_app, filename, file_size, file_url)) =
            ugc_details(session, ugc_id, cancel).await
        {
            return Ok(WorkshopResolution::Legacy {
                app_id: ugc_app.or(app_id).unwrap_or(0),
                item_id: ugc_id,
                filename,
                file_size,
                file_url,
            });
        }
    }
    check_cancel(cancel)?;
    // Sin URL de UGC details (tipico en anonimo): el id es el manifest gid.
    let app_id = app_id.ok_or_else(|| {
        Error::Config(
            "falta -app <id>: sin UGC details (sesion anonima o item sin URL) \
             -ugc se trata como manifest gid del depot de workshop de la app"
                .into(),
        )
    })?;
    resolve_workshop_depot(
        session,
        app_id,
        ugc_id,
        depot_override,
        provided_keys,
        provided_key,
        cancel,
    )
    .await
}

/// Corre `attempt` sobre la costura de sesion unica: prepara la
/// autenticacion fuera del runtime (prompt de contrasena sin bloquear
/// workers), entra anonimo o con cuenta segun `auth.username`, y si el
/// refresh token guardado es rechazado lo borra y reintenta una vez con
/// contrasena. Bloqueante para el caller; adentro corre un runtime
/// tokio acotado (2 workers) que muere al volver.
fn run_with_session<T, F, Fut>(
    auth: &AuthOptions,
    cancel: &CancelToken,
    mut attempt: F,
) -> Result<T, Error>
where
    F: FnMut(Session) -> Fut,
    Fut: std::future::Future<Output = Result<T, AttemptError>>,
{
    let prepared = prepare_initial(auth)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| Error::Io(format!("runtime CM: {e}")))?;
    let first = runtime.block_on(async {
        let session = connect_session(&prepared, cancel).await?;
        attempt(session).await
    });
    match first {
        Ok(resolved) => Ok(resolved),
        Err(AttemptError::Other(e)) => Err(e),
        Err(AttemptError::TokenRejected(rejection)) => {
            // Solo el intento con token puede dar TokenRejected, y ocurre
            // en el login: todavia no se consumio ningun secreto del
            // intento (p. ej. la password de branch sigue disponible).
            let PreparedAuth::Token {
                account,
                store,
                machine_id,
                login_id,
                ..
            } = &prepared
            else {
                return Err(rejection);
            };
            eprintln!(
                "aviso: el refresh token guardado fue rechazado ({rejection}); \
                 se borra y se pide contraseña."
            );
            let _ = store.set_refresh_token(account, None, None);
            let prepared = prepare_password(
                auth,
                account,
                store.clone(),
                machine_id.clone(),
                *login_id,
                "token guardado rechazado y borrado; ",
            )?;
            runtime
                .block_on(async {
                    let session = connect_session(&prepared, cancel).await?;
                    attempt(session).await
                })
                .map_err(|e| match e {
                    AttemptError::Other(err) | AttemptError::TokenRejected(err) => err,
                })
        }
    }
}

/// Resuelve un depot por la costura CM unica: sesion anonima o con
/// cuenta segun `auth.username`, PICS propio, branch protegida si
/// aplica (`branch_password` de `DDM_BRANCH_PASSWORD` o prompt TTY si
/// `allow_branch_prompt`), depot key, manifest request code, servidores
/// CDN y manifest parseado.
///
/// Con cuenta: refresh token guardado vigente primero; si Steam lo
/// rechaza se borra y se cae a contraseña (env/archivo/prompt, nunca
/// argv; en sidecar sin prompt). El login con contraseña se manda una
/// sola vez, con deadline total y cancelación. Fallos de auth salen
/// `Error::Auth` (CLI exit 5), branch sin password `NotImplemented`
/// (exit 4), password rechazada `Config` (exit 2).
#[allow(clippy::too_many_arguments)]
pub fn resolve(
    app_id: u32,
    depot_id: Option<u32>,
    branch: &str,
    manifest_id: Option<u64>,
    auth: &AuthOptions,
    branch_password: Option<BranchPassword>,
    allow_branch_prompt: bool,
    cancel: &CancelToken,
) -> Result<ResolvedDepot, Error> {
    // La password se consume una sola vez, en el desbloqueo (despues del
    // login): si el token guardado es rechazado y se reintenta con
    // contrasena de cuenta, la de branch sigue disponible en la celda.
    let password = std::rc::Rc::new(std::cell::RefCell::new(branch_password));
    run_with_session(auth, cancel, move |session| {
        let password = password.clone();
        async move {
            let mut pw = password.borrow_mut().take();
            let result = resolve_depot_async(
                &session,
                app_id,
                depot_id,
                branch,
                manifest_id,
                cancel,
                &mut pw,
                allow_branch_prompt,
            )
            .await;
            if pw.is_some() {
                *password.borrow_mut() = pw;
            }
            result.map_err(AttemptError::Other)
        }
    })
}

/// Compatibilidad: resolucion anonima con password de branch explicita.
pub fn resolve_anonymous_with_password(
    app_id: u32,
    depot_id: Option<u32>,
    branch: &str,
    manifest_id: Option<u64>,
    cancel: &CancelToken,
    password: Option<BranchPassword>,
    allow_prompt: bool,
) -> Result<ResolvedDepot, Error> {
    resolve(
        app_id,
        depot_id,
        branch,
        manifest_id,
        &AuthOptions::default(),
        password,
        allow_prompt,
        cancel,
    )
}

/// Compatibilidad: resolucion anonima, password de branch del entorno
/// `DDM_BRANCH_PASSWORD` o del archivo `DDM_BRANCH_PASSWORD_FILE` (sin
/// prompt): camino sidecar.
pub fn resolve_anonymous(
    app_id: u32,
    depot_id: Option<u32>,
    branch: &str,
    manifest_id: Option<u64>,
    cancel: &CancelToken,
) -> Result<ResolvedDepot, Error> {
    resolve_anonymous_with_password(
        app_id,
        depot_id,
        branch,
        manifest_id,
        cancel,
        BranchPassword::from_env_or_file()?,
        false,
    )
}

/// Resuelve un item de Workshop por la misma costura CM: sesion
/// autenticada si `auth.username`, anonima si no. Legacy y apps
/// gratuitas/que permiten anonimo descargan sin cuenta; con cuenta
/// dueña, el depot de workshop y UGC details (`-ugc` legacy) usan la
/// licencia de la sesion. El resto falla con error honesto clasificable
/// por BlueStar (ver `workshop.rs`).
#[allow(clippy::too_many_arguments)]
pub fn resolve_workshop(
    app_id: Option<u32>,
    pubfile: Option<u64>,
    ugc: Option<u64>,
    depot_override: Option<u32>,
    provided_keys: &[(u32, [u8; 32])],
    provided_key: Option<[u8; 32]>,
    auth: &AuthOptions,
    cancel: &CancelToken,
) -> Result<WorkshopResolution, Error> {
    run_with_session(auth, cancel, move |session| async move {
        resolve_workshop_async(
            &session,
            app_id,
            pubfile,
            ugc,
            depot_override,
            provided_keys,
            provided_key,
            cancel,
        )
        .await
        .map_err(AttemptError::Other)
    })
}

/// Compatibilidad: Workshop en sesion anonima.
#[allow(clippy::too_many_arguments)]
pub fn resolve_workshop_anonymous(
    app_id: Option<u32>,
    pubfile: Option<u64>,
    ugc: Option<u64>,
    depot_override: Option<u32>,
    provided_keys: &[(u32, [u8; 32])],
    provided_key: Option<[u8; 32]>,
    cancel: &CancelToken,
) -> Result<WorkshopResolution, Error> {
    resolve_workshop(
        app_id,
        pubfile,
        ugc,
        depot_override,
        provided_keys,
        provided_key,
        &AuthOptions::default(),
        cancel,
    )
}

/// Resultado de un login-solo verificado contra Steam. Sin secretos.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginOutcome {
    pub account: String,
    pub steam_id: Option<u64>,
    /// `refresh_token` (sesión guardada) o `password` (login nuevo).
    pub via: &'static str,
    /// El refresh token quedó persistido en el almacén de sesión.
    pub token_saved: bool,
}

/// Login-solo: establece la sesión con cuenta por la misma costura que
/// las descargas (refresh token guardado, o contraseña por
/// entorno/archivo/prompt + Guard; en sidecar sin prompt) y la cierra
/// sin descargar nada. Fuerza `remember_password`: el sentido del modo
/// es dejar la sesión guardada para las corridas siguientes; si el
/// token no se pudo persistir es error, no éxito a medias.
pub fn login_only(auth: &AuthOptions, cancel: &CancelToken) -> Result<LoginOutcome, Error> {
    if auth.qr && auth.username.is_some() {
        return Err(Error::Config(
            "-qr no se combina con -username: la cuenta sale del escaneo".into(),
        ));
    }
    let known_account = auth
        .username
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(str::to_string);
    if known_account.is_none() && !auth.qr {
        return Err(Error::Config(
            "login-solo requiere -username <cuenta> o -qr".into(),
        ));
    }
    let auth = AuthOptions {
        username: known_account.clone(),
        remember_password: true,
        ..auth.clone()
    };
    let (steam_id, via, session_account) =
        run_with_session(&auth, cancel, move |session| async move {
            Ok((session.steam_id, session.via, session.account.clone()))
        })?;
    let account = session_account
        .or(known_account)
        .ok_or_else(|| Error::Auth("login sin cuenta identificada".into()))?;
    let token_saved = SessionStore::from_env_or_default()
        .refresh_token(&account)?
        .is_some();
    if !token_saved {
        return Err(Error::Io(format!(
            "login de {account} ok pero el refresh token no quedo guardado en el \\
             almacen de sesion; revisa permisos de DDM_SESSION_FILE"
        )));
    }
    Ok(LoginOutcome {
        account,
        steam_id,
        via,
        token_saved,
    })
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
                        CmManifestInfo::plain("previous".into(), 111, 10, 5),
                        CmManifestInfo::plain("public".into(), 222, 20, 8),
                    ],
                },
            ],
            branches: vec![],
            private_branches: false,
            workshop_depot: None,
        }
    }

    #[test]
    fn select_public_default_y_branch() {
        let app = app_fixture();
        let (depot, info) = select_depot_manifest(&app, None, "public", None).unwrap();
        assert_eq!((depot, info.gid), (481, Some(222)));
        let (_, info) = select_depot_manifest(&app, Some(481), "previous", None).unwrap();
        assert_eq!(info.gid, Some(111));
        // manifest_id pisa el gid del branch.
        let (_, info) = select_depot_manifest(&app, Some(481), "public", Some(999)).unwrap();
        assert_eq!(info.gid, Some(999));
    }

    #[test]
    fn select_errores_honestos() {
        let app = app_fixture();
        assert!(select_depot_manifest(&app, Some(123), "public", None).is_err());
        assert!(select_depot_manifest(&app, None, "beta", None).is_err());
        let mut multi = app_fixture();
        multi.depots.push(CmDepot {
            depot_id: 482,
            manifests: vec![CmManifestInfo::plain("public".into(), 333, 1, 1)],
        });
        // Varios depots sin -depot: error listandolos, no eleccion silenciosa.
        assert!(select_depot_manifest(&multi, None, "public", None).is_err());
        assert!(select_depot_manifest(&multi, Some(482), "public", None).is_ok());
    }

    #[test]
    fn unwrap_zip_stored_y_passthrough() {
        assert_eq!(unwrap_manifest_container(b"raw").unwrap(), b"raw");
        let mut zip = Vec::new();
        zip.extend_from_slice(b"PK\x03\x04");
        zip.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&4u32.to_le_bytes());
        zip.extend_from_slice(&4u32.to_le_bytes());
        zip.extend_from_slice(&10u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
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

    // Fixture appinfo con branch protegida: forma _2 y forma vieja.
    fn appinfo_fixture() -> Vec<u8> {
        let enc = "aa".repeat(16);
        let enc_old = "bb".repeat(16);
        format!(
            r#""appinfo"
{{
    "common" {{ "name" "Fixture" }}
    "depots"
    {{
        "481"
        {{
            "manifests"
            {{
                "public" {{ "gid" "222" "size" "20" "download" "8" }}
            }}
            "encryptedmanifests"
            {{
                "beta" {{ "encrypted_gid_2" "{enc}" "encrypted_size_2" "{enc}" "encrypted_download_2" "{enc}" }}
                "vieja" {{ "gid" "{enc_old}" "size" "{enc_old}" "download" "{enc_old}" }}
            }}
        }}
        "branches"
        {{
            "public" {{ "buildid" "10" }}
            "beta" {{ "buildid" "11" "pwdrequired" "1" "description" "Beta" }}
        }}
        "privatebranches" "1"
    }}
}}"#
        )
        .into_bytes()
    }

    #[test]
    fn appinfo_branch_protegida_no_se_descarta() {
        let app = parse_appinfo(480, &appinfo_fixture()).unwrap();
        assert_eq!(app.app_name.as_deref(), Some("Fixture"));
        assert!(app.private_branches);
        assert!(app.branch_pwd_required("beta"));
        assert!(!app.branch_pwd_required("public"));
        // Regresion: el gid cifrado llega a select (antes se descartaba
        // y el error de branch protegida era inalcanzable).
        let (depot, info) = select_depot_manifest(&app, None, "beta", None).unwrap();
        assert_eq!(depot, 481);
        assert!(info.encrypted);
        assert_eq!(info.gid, None);
        assert_eq!(info.encrypted_gid, Some([0xaa; 16]));
        let (_, vieja) = select_depot_manifest(&app, None, "vieja", None).unwrap();
        assert!(vieja.encrypted);
        assert_eq!(vieja.encrypted_gid, Some([0xbb; 16]));
        let (_, public) = select_depot_manifest(&app, None, "public", None).unwrap();
        assert_eq!(public.gid, Some(222));
    }

    fn encrypt_value(value: u64, hash: &[u8; 32]) -> [u8; 16] {
        use aes::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyInit};
        let mut buf = [0u8; 16];
        buf[..8].copy_from_slice(&value.to_le_bytes());
        let out = ecb::Encryptor::<aes::Aes256>::new(hash.into())
            .encrypt_padded_mut::<Pkcs7>(&mut buf, 8)
            .unwrap();
        out.try_into().unwrap()
    }

    #[test]
    fn decrypt_encrypted_gid_fixture() {
        let hash = [7u8; 32];
        let block = encrypt_value(12345678901234567890, &hash);
        assert_eq!(
            decrypt_encrypted_value(&block, &hash).unwrap(),
            12345678901234567890
        );
        // Clave erronea: error, no gid basura.
        assert!(decrypt_encrypted_value(&block, &[9u8; 32]).is_err());
    }

    #[test]
    fn beta_password_response_mock() {
        use steam_vent_proto::steammessages_clientserver_2::cmsg_client_check_app_beta_password_response::BetaPassword;
        let hash_hex = "07".repeat(32);
        let response = CMsgClientCheckAppBetaPasswordResponse {
            eresult: Some(1),
            betapasswords: vec![
                BetaPassword {
                    betaname: Some("beta".into()),
                    betapassword: Some(hash_hex.clone()),
                    betadescription: Some("Beta".into()),
                    ..Default::default()
                },
                BetaPassword {
                    betaname: Some("otra".into()),
                    betapassword: Some("08".repeat(32)),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let unlocked = unlocked_from_response(&response).unwrap();
        assert_eq!(unlocked.len(), 2);
        assert_eq!(unlocked[0].name, "beta");
        assert_eq!(unlocked[0].hash_hex(), hash_hex);
        // El Debug nunca muestra el hash.
        assert!(!format!("{:?}", unlocked[0]).contains(&hash_hex));

        let rejected = CMsgClientCheckAppBetaPasswordResponse {
            eresult: Some(5),
            ..Default::default()
        };
        assert!(unlocked_from_response(&rejected).is_err());

        let malformed = CMsgClientCheckAppBetaPasswordResponse {
            eresult: Some(1),
            betapasswords: vec![BetaPassword {
                betaname: Some("beta".into()),
                betapassword: Some("no-hex".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(unlocked_from_response(&malformed).is_err());
    }

    #[test]
    fn request_builders_con_branch_y_hash() {
        let unlocked = UnlockedBranch {
            name: "beta".into(),
            password_hash: [7u8; 32],
        };
        let req = manifest_request_code_request(480, 481, 999, "beta", Some(&unlocked));
        assert_eq!(req.app_id, Some(480));
        assert_eq!(req.depot_id, Some(481));
        assert_eq!(req.manifest_id, Some(999));
        assert_eq!(req.app_branch.as_deref(), Some("beta"));
        assert_eq!(
            req.branch_password_hash.as_deref(),
            Some("07".repeat(32).as_str())
        );
        // Public sin hash: sin campos de branch, como el camino clasico.
        let req = manifest_request_code_request(480, 481, 999, "public", None);
        assert_eq!(req.app_branch, None);
        assert_eq!(req.branch_password_hash, None);

        let private = private_beta_request(480, 4242, "beta", &unlocked);
        assert_eq!(private.appid, Some(480));
        assert_eq!(private.access_token, Some(4242));
        assert_eq!(private.beta_name.as_deref(), Some("beta"));
        assert_eq!(private.password_hash, Some(vec![7u8; 32]));

        let password = BranchPassword::new("fixture".into()).unwrap();
        let check = check_app_beta_password_request(480, &password);
        assert_eq!(check.app_id, Some(480));
        assert_eq!(check.betapassword.as_deref(), Some("fixture"));
        assert!(!format!("{password:?}").contains("fixture"));
    }

    #[test]
    fn depot_section_texto_y_binario() {
        // Texto: manifests directos de un depot conocido.
        let text = br#""481"
{
    "manifests"
    {
        "oculta" { "gid" "555" "size" "10" "download" "5" }
    }
}"#;
        let depots = parse_depot_section(text, Some(481)).unwrap();
        assert_eq!(depots.len(), 1);
        assert_eq!(depots[0].depot_id, 481);
        assert_eq!(depots[0].manifests[0].gid, Some(555));

        // Binario KV: { "481" { "manifests" { "oculta" { "gid" "777" } } } }
        fn obj(out: &mut Vec<u8>, key: &str) {
            out.push(0);
            out.extend_from_slice(key.as_bytes());
            out.push(0);
        }
        fn string(out: &mut Vec<u8>, key: &str, value: &str) {
            out.push(1);
            out.extend_from_slice(key.as_bytes());
            out.push(0);
            out.extend_from_slice(value.as_bytes());
            out.push(0);
        }
        let mut bin = Vec::new();
        obj(&mut bin, "481");
        obj(&mut bin, "manifests");
        obj(&mut bin, "oculta");
        string(&mut bin, "gid", "777");
        string(&mut bin, "size", "10");
        bin.push(8); // fin oculta
        bin.push(8); // fin manifests
        bin.push(8); // fin 481
        bin.push(8); // fin raiz
        let depots = parse_depot_section(&bin, None).unwrap();
        assert_eq!(depots.len(), 1);
        assert_eq!(depots[0].depot_id, 481);
        assert_eq!(depots[0].manifests[0].branch, "oculta");
        assert_eq!(depots[0].manifests[0].gid, Some(777));

        // Merge sobre la app: la branch oculta aparece.
        let mut app = app_fixture();
        merge_depots(&mut app, depots);
        let (_, info) = select_depot_manifest(&app, None, "oculta", None).unwrap();
        assert_eq!(info.gid, Some(777));
    }

    #[test]
    fn parse_appinfo_workshopdepot_compartido() {
        // El mismo PICS propio que lee branches/encryptedmanifests
        // expone workshopdepot para el camino Workshop.
        let buffer = br#""appinfo"
{
    "common" { "name" "Fixture" }
    "depots"
    {
        "workshopdepot" "1234"
        "481"
        {
            "manifests"
            {
                "public" { "gid" "222" "size" "20" "download" "8" }
            }
        }
    }
}"#;
        let app = parse_appinfo(480, buffer).unwrap();
        assert_eq!(app.workshop_depot, Some(1234));
        assert_eq!(app.depots.len(), 1);
        assert_eq!(app.depots[0].depot_id, 481);
    }

    #[test]
    fn costura_sin_username_es_anonima() {
        // Sin -username la costura unica entra anonima (depot y
        // Workshop); con username vacio es error de config, no anonimo
        // silencioso.
        assert!(matches!(
            prepare_initial(&AuthOptions::default()),
            Ok(PreparedAuth::Anonymous)
        ));
        let vacio = AuthOptions {
            username: Some("  ".into()),
            ..Default::default()
        };
        assert!(matches!(prepare_initial(&vacio), Err(Error::Config(_))));
    }
    #[test]
    fn mapeo_errores_login_ambas_formas() {
        // Trampa aurelia: BeginAuth rechazado llega como ApiError.
        let e = map_connection_error(ConnectionError::Network(NetworkError::ApiError(
            EResult::InvalidPassword,
        )));
        assert!(matches!(e, Error::Auth(_)), "{e}");
        assert!(e.to_string().contains("InvalidPassword"), "{e}");
        assert!(e.to_string().contains("contraseña"), "{e}");
        // Y el logon final llega como LoginError.
        let e = map_connection_error(ConnectionError::LoginError(LoginError::InvalidCredentials));
        assert!(matches!(e, Error::Auth(_)), "{e}");
        for (err, needle) in [
            (
                ConnectionError::Network(NetworkError::ApiError(EResult::RateLimitExceeded)),
                "limitó",
            ),
            (
                ConnectionError::LoginError(LoginError::RateLimited),
                "limitó",
            ),
            (
                ConnectionError::Network(NetworkError::ApiError(EResult::NeedCaptcha)),
                "captcha",
            ),
            (
                ConnectionError::Network(NetworkError::ApiError(
                    EResult::AccountLoginDeniedNeedTwoFactor,
                )),
                "Steam Guard",
            ),
            (
                ConnectionError::LoginError(LoginError::SteamGuardRequired),
                "Steam Guard",
            ),
            (
                ConnectionError::LoginError(LoginError::AccessToken(RefreshTokenError::Expired)),
                "expiró",
            ),
            (ConnectionError::Aborted, "cancelado"),
            (
                ConnectionError::UnsupportedConfirmationAction(vec![]),
                "confirmación",
            ),
        ] {
            let e = map_connection_error(err);
            assert!(matches!(e, Error::Auth(_)), "{e}");
            assert!(e.to_string().contains(needle), "{needle} en {e}");
        }
        // Red sin clasificar sigue siendo red, no auth.
        let e = map_connection_error(ConnectionError::Network(NetworkError::Timeout));
        assert!(matches!(e, Error::Network(_)), "{e}");
    }

    #[test]
    fn rechazo_credenciales_para_fallback_token() {
        assert!(is_credential_rejection(&ConnectionError::LoginError(
            LoginError::InvalidCredentials
        )));
        assert!(is_credential_rejection(&ConnectionError::Network(
            NetworkError::ApiError(EResult::Revoked)
        )));
        // Rate limit / red NO deben borrar token ni caer a contraseña.
        assert!(!is_credential_rejection(&ConnectionError::LoginError(
            LoginError::RateLimited
        )));
        assert!(!is_credential_rejection(&ConnectionError::Network(
            NetworkError::Timeout
        )));
        assert!(!is_credential_rejection(&ConnectionError::Network(
            NetworkError::ApiError(EResult::NeedCaptcha)
        )));
    }

    #[test]
    fn login_id_derivado_estable_y_no_cero() {
        assert_eq!(derive_login_id("abc"), derive_login_id("abc"));
        assert_ne!(derive_login_id("abc"), 0);
        assert_ne!(derive_login_id("abc"), derive_login_id("abd"));
    }

    #[test]
    fn qr_challenge_url_y_render() {
        assert!(valid_challenge_url("https://s.team/q/abc123"));
        assert!(valid_challenge_url("https://store.steampowered.com/q/x"));
        assert!(!valid_challenge_url("http://s.team/q/abc"));
        assert!(!valid_challenge_url("https://evil.example/q/abc"));
        assert!(!valid_challenge_url("https://s.team/q/a b"));
        let ascii = render_qr_terminal("https://s.team/q/abc123").unwrap();
        assert!(ascii.contains('█') || ascii.contains('▀'));
        assert!(ascii.lines().count() > 10);
    }

    #[test]
    fn qr_begin_poll_fixture_rotacion_y_exito() {
        use steam_vent_proto::protobuf::Message as _;
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut begin = CAuthentication_BeginAuthSessionViaQR_Response::new();
        begin.client_id = Some(111);
        begin.challenge_url = Some("https://s.team/q/uno".into());
        begin.request_id = Some(vec![1u8; 16]);
        begin.interval = Some(0.0);
        let mut poll1 = CAuthentication_PollAuthSessionStatus_Response::new();
        poll1.new_client_id = Some(222);
        poll1.new_challenge_url = Some("https://s.team/q/dos".into());
        let mut poll2 = CAuthentication_PollAuthSessionStatus_Response::new();
        poll2.refresh_token = Some("token-de-fixture".into());
        poll2.account_name = Some("cuenta_qr".into());
        poll2.new_guard_data = Some("guard-fixture".into());
        let bodies = vec![
            begin.write_to_bytes().unwrap(),
            poll1.write_to_bytes().unwrap(),
            poll2.write_to_bytes().unwrap(),
        ];
        let server = std::thread::spawn(move || {
            for body in bodies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                // Leer headers + body segun content-length.
                let mut need = None::<usize>;
                loop {
                    let n = stream.read(&mut chunk).unwrap();
                    if n == 0 { break; }
                    buf.extend_from_slice(&chunk[..n]);
                    if need.is_none() {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&buf[..pos]).to_lowercase();
                            let len: usize = head.lines()
                                .find_map(|l| l.strip_prefix("content-length:"))
                                .and_then(|v| v.trim().parse().ok())
                                .unwrap_or(0);
                            need = Some(pos + 4 + len);
                        }
                    }
                    if let Some(total) = need {
                        if buf.len() >= total { break; }
                    }
                }
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nx-eresult: 1\r\ncontent-type: application/octet-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
                stream.write_all(&body).unwrap();
            }
        });
        std::env::set_var("DDM_QR_AUTH_BASE", format!("http://{addr}"));
        std::env::remove_var("https_proxy");
        std::env::remove_var("HTTPS_PROXY");
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_cb = seen.clone();
        let cb: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |url: &str| {
            seen_cb.lock().unwrap().push(url.to_string());
        });
        let cancel = CancelToken::new();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = runtime.block_on(qr_begin_poll(Some(&cb), &cancel));
        std::env::remove_var("DDM_QR_AUTH_BASE");
        server.join().unwrap();
        let tokens = result.unwrap();
        assert_eq!(tokens.account, "cuenta_qr");
        assert_eq!(tokens.refresh_token, "token-de-fixture");
        assert_eq!(tokens.guard_data.as_deref(), Some("guard-fixture"));
        assert_eq!(
            *seen.lock().unwrap(),
            vec!["https://s.team/q/uno".to_string(), "https://s.team/q/dos".to_string()]
        );
    }
}
