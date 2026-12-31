//! Parser del formato `.manifest` de Steam (contenedor por secciones +
//! payload protobuf), escrito desde la especificacion observable del
//! formato: magics de seccion y numeros de campo del mensaje
//! `ContentManifestPayload` / `ContentManifestMetadata` de Valve.
//! Sin dependencias de protobuf: lector wire minimo y acotado.

use crate::Error;

/// Magics de seccion del contenedor `.manifest` real que sirve el CDN
/// (verificado en vivo contra Spacewar 481, 2026-12-30): payload
/// protobuf, metadata protobuf, firma y fin.
pub const MAGIC_PAYLOAD: u32 = 0x71F6_17D0;
/// En manifests reales es la seccion de firma. Fixtures viejos lo usaban
/// como payload: se acepta como payload solo si es la primera seccion.
pub const MAGIC_PAYLOAD_LEGACY: u32 = 0x1B81_B817;
pub const MAGIC_METADATA: u32 = 0x1F48_12BE;
pub const MAGIC_METADATA_LEGACY: u32 = 0x1F4D_B10B;
pub const MAGIC_SIGNATURE: u32 = 0x1B81_B817;
/// Magic de fin real del contenedor v5 (literatura SteamKit/JavaSteam).
pub const MAGIC_END: u32 = 0x32C4_15AB;
/// Magic de fin que usaban fixtures viejos nuestros; se acepta por compat.
pub const MAGIC_END_LEGACY: u32 = 0xD64B_F064;
/// Magic del formato binario viejo Steam3 (manifest v4, sin protobuf).
pub const MAGIC_V4: u32 = 0x1634_9781;

/// Flags de archivo del manifest (bits observables del formato).
pub mod flags {
    pub const EXECUTABLE: u32 = 32;
    pub const DIRECTORY: u32 = 64;
    pub const SYMLINK: u32 = 512;
}

/// Serde para `[u8; 20]` como hex (manifest instalado en JSON, delta).
pub mod hex20 {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(v: &[u8; 20], ser: S) -> Result<S::Ok, S::Error> {
        ser.serialize_str(&super::hex(v))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<[u8; 20], D::Error> {
        let s = String::deserialize(de)?;
        super::parse_hex20(&s).ok_or_else(|| serde::de::Error::custom("sha hex invalido"))
    }
}
pub mod opt_hex20 {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(v: &Option<[u8; 20]>, ser: S) -> Result<S::Ok, S::Error> {
        match v {
            Some(b) => ser.serialize_some(&super::hex(b)),
            None => ser.serialize_none(),
        }
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Option<[u8; 20]>, D::Error> {
        let s = Option::<String>::deserialize(de)?;
        match s {
            None => Ok(None),
            Some(s) => super::parse_hex20(&s)
                .map(Some)
                .ok_or_else(|| serde::de::Error::custom("sha hex invalido")),
        }
    }
}

pub fn parse_hex20(s: &str) -> Option<[u8; 20]> {
    let s = s.trim();
    if s.len() != 40 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 20];
    for i in 0..20 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ChunkData {
    #[serde(with = "hex20")]
    pub sha: [u8; 20],
    pub crc: u32,
    pub offset: u64,
    pub cb_original: u32,
    pub cb_compressed: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FileMapping {
    pub filename: String,
    pub size: u64,
    pub flags: u32,
    #[serde(default, with = "opt_hex20")]
    pub sha_filename: Option<[u8; 20]>,
    #[serde(default, with = "opt_hex20")]
    pub sha_content: Option<[u8; 20]>,
    #[serde(default)]
    pub chunks: Vec<ChunkData>,
    #[serde(default)]
    pub linktarget: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Manifest {
    pub depot_id: u32,
    pub gid: u64,
    #[serde(default)]
    pub filenames_encrypted: bool,
    /// 4 = binario Steam3, 5 = contenedor protobuf. 0 en structs armados
    /// a mano se interpreta como 5.
    #[serde(default = "default_format_version")]
    pub format_version: u32,
    #[serde(default)]
    pub creation_time: u32,
    #[serde(default)]
    pub cb_disk_original: u64,
    #[serde(default)]
    pub cb_disk_compressed: u64,
    #[serde(default)]
    pub unique_chunks: u32,
    #[serde(default)]
    pub crc_encrypted: u32,
    #[serde(default)]
    pub crc_clear: u32,
    /// Secciones v5 desconocidas saltadas al parsear (forward-compat).
    #[serde(default, skip_serializing)]
    pub unknown_sections: usize,
    #[serde(default)]
    pub files: Vec<FileMapping>,
}

fn default_format_version() -> u32 {
    5
}

impl Default for Manifest {
    fn default() -> Self {
        Self {
            depot_id: 0,
            gid: 0,
            filenames_encrypted: false,
            format_version: 5,
            creation_time: 0,
            cb_disk_original: 0,
            cb_disk_compressed: 0,
            unique_chunks: 0,
            crc_encrypted: 0,
            crc_clear: 0,
            unknown_sections: 0,
            files: Vec::new(),
        }
    }
}

impl Manifest {
    pub fn installed_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }
    pub fn download_bytes(&self) -> u64 {
        self.files
            .iter()
            .flat_map(|f| f.chunks.iter())
            .map(|c| c.cb_compressed as u64)
            .sum()
    }
    pub fn chunk_count(&self) -> usize {
        self.files.iter().map(|f| f.chunks.len()).sum()
    }
}

// ---- lector protobuf wire minimo (varint, fixed32, length-delimited) ----
struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    fn eof(&self) -> bool {
        self.pos >= self.buf.len()
    }
    fn varint(&mut self) -> Result<u64, Error> {
        let mut result: u64 = 0;
        for i in 0..10 {
            let byte = *self
                .buf
                .get(self.pos)
                .ok_or_else(|| Error::Manifest("varint truncado".into()))?;
            self.pos += 1;
            result |= ((byte & 0x7f) as u64) << (7 * i);
            if byte & 0x80 == 0 {
                return Ok(result);
            }
        }
        Err(Error::Manifest("varint demasiado largo".into()))
    }
    fn tag(&mut self) -> Result<(u32, u32), Error> {
        let v = self.varint()?;
        Ok(((v >> 3) as u32, (v & 7) as u32))
    }
    fn bytes(&mut self) -> Result<&'a [u8], Error> {
        let len = self.varint()? as usize;
        let end = self
            .pos
            .checked_add(len)
            .filter(|e| *e <= self.buf.len())
            .ok_or_else(|| Error::Manifest("campo length-delimited fuera de rango".into()))?;
        let out = &self.buf[self.pos..end];
        self.pos = end;
        Ok(out)
    }
    fn fixed32(&mut self) -> Result<u32, Error> {
        let end = self.pos + 4;
        let slice = self
            .buf
            .get(self.pos..end)
            .ok_or_else(|| Error::Manifest("fixed32 truncado".into()))?;
        self.pos = end;
        Ok(u32::from_le_bytes(slice.try_into().unwrap()))
    }
    fn skip(&mut self, wire: u32) -> Result<(), Error> {
        match wire {
            0 => {
                self.varint()?;
            }
            1 => {
                self.pos = (self.pos + 8).min(self.buf.len());
            }
            2 => {
                self.bytes()?;
            }
            5 => {
                self.fixed32()?;
            }
            _ => return Err(Error::Manifest(format!("wire type desconocido {wire}"))),
        }
        Ok(())
    }
}

fn parse_chunk(buf: &[u8]) -> Result<ChunkData, Error> {
    let mut r = Reader::new(buf);
    let mut chunk = ChunkData::default();
    while !r.eof() {
        let (field, wire) = r.tag()?;
        match (field, wire) {
            (1, 2) => {
                let sha = r.bytes()?;
                if sha.len() != 20 {
                    return Err(Error::Manifest("chunk sha no tiene 20 bytes".into()));
                }
                chunk.sha.copy_from_slice(sha);
            }
            (2, 5) => chunk.crc = r.fixed32()?,
            (3, 0) => chunk.offset = r.varint()?,
            (4, 0) => chunk.cb_original = r.varint()? as u32,
            (5, 0) => chunk.cb_compressed = r.varint()? as u32,
            _ => r.skip(wire)?,
        }
    }
    Ok(chunk)
}

fn parse_file(buf: &[u8]) -> Result<FileMapping, Error> {
    let mut r = Reader::new(buf);
    let mut file = FileMapping::default();
    while !r.eof() {
        let (field, wire) = r.tag()?;
        match (field, wire) {
            (1, 2) => {
                file.filename = String::from_utf8_lossy(r.bytes()?).into_owned();
            }
            (2, 0) => file.size = r.varint()?,
            (3, 0) => file.flags = r.varint()? as u32,
            (4, 2) => {
                let sha = r.bytes()?;
                if sha.len() == 20 && sha.iter().any(|b| *b != 0) {
                    let mut out = [0u8; 20];
                    out.copy_from_slice(sha);
                    file.sha_filename = Some(out);
                }
            }
            (5, 2) => {
                let sha = r.bytes()?;
                if sha.len() == 20 && sha.iter().any(|b| *b != 0) {
                    let mut out = [0u8; 20];
                    out.copy_from_slice(sha);
                    file.sha_content = Some(out);
                }
            }
            (6, 2) => file.chunks.push(parse_chunk(r.bytes()?)?),
            (7, 2) => {
                file.linktarget = Some(String::from_utf8_lossy(r.bytes()?).into_owned());
            }
            _ => r.skip(wire)?,
        }
    }
    Ok(file)
}

fn parse_payload(buf: &[u8], manifest: &mut Manifest) -> Result<(), Error> {
    let mut r = Reader::new(buf);
    while !r.eof() {
        let (field, wire) = r.tag()?;
        match (field, wire) {
            (1, 2) => manifest.files.push(parse_file(r.bytes()?)?),
            _ => r.skip(wire)?,
        }
    }
    Ok(())
}

fn parse_metadata(buf: &[u8], manifest: &mut Manifest) -> Result<(), Error> {
    let mut r = Reader::new(buf);
    while !r.eof() {
        let (field, wire) = r.tag()?;
        match (field, wire) {
            (1, 0) => manifest.depot_id = r.varint()? as u32,
            (2, 0) => manifest.gid = r.varint()?,
            (3, 0) => manifest.creation_time = r.varint()? as u32,
            (4, 0) => manifest.filenames_encrypted = r.varint()? != 0,
            (5, 0) => manifest.cb_disk_original = r.varint()?,
            (6, 0) => manifest.cb_disk_compressed = r.varint()?,
            (7, 0) => manifest.unique_chunks = r.varint()? as u32,
            (8, 0) => manifest.crc_encrypted = r.varint()? as u32,
            (9, 0) => manifest.crc_clear = r.varint()? as u32,
            _ => r.skip(wire)?,
        }
    }
    Ok(())
}

/// Parsea un `.manifest` completo (secciones magic+len+payload).
/// Tambien acepta el payload protobuf pelado (sin contenedor) como
/// fallback para fixtures y manifests ya extraidos.
pub fn parse_manifest(data: &[u8]) -> Result<Manifest, Error> {
    let mut manifest = Manifest::default();
    if data.len() < 8 {
        return Err(Error::Manifest("manifest demasiado corto".into()));
    }
    let first_magic = u32::from_le_bytes(data[0..4].try_into().unwrap());
    if first_magic == MAGIC_V4 {
        return parse_manifest_v4(data);
    }
    if !matches!(
        first_magic,
        MAGIC_PAYLOAD | MAGIC_PAYLOAD_LEGACY | MAGIC_METADATA | MAGIC_METADATA_LEGACY
    ) {
        // Payload pelado.
        parse_payload(data, &mut manifest)?;
        if manifest.files.is_empty() {
            return Err(Error::Manifest(
                "ni contenedor .manifest ni payload protobuf reconocible".into(),
            ));
        }
        return Ok(manifest);
    }
    let mut pos = 0usize;
    let mut section_index = 0usize;
    while pos + 8 <= data.len() {
        let magic = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap());
        if magic == MAGIC_END || magic == MAGIC_END_LEGACY {
            break;
        }
        let len = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let start = pos + 8;
        let end = start
            .checked_add(len)
            .filter(|e| *e <= data.len())
            .ok_or_else(|| Error::Manifest("seccion fuera de rango".into()))?;
        let section = &data[start..end];
        match magic {
            MAGIC_PAYLOAD => parse_payload(section, &mut manifest)?,
            // Firma en manifests reales; payload solo en fixtures viejos
            // donde era la primera (y unica) seccion de payload.
            MAGIC_SIGNATURE if section_index > 0 => {}
            MAGIC_PAYLOAD_LEGACY => parse_payload(section, &mut manifest)?,
            MAGIC_METADATA | MAGIC_METADATA_LEGACY => parse_metadata(section, &mut manifest)?,
            // Forward-compat: una seccion futura desconocida se salta por
            // longitud en vez de romper el parseo (el payload sigue siendo
            // obligatorio y no vacio, ver abajo).
            _ => manifest.unknown_sections += 1,
        }
        pos = end;
        section_index += 1;
    }
    if manifest.files.is_empty() {
        return Err(Error::Manifest("manifest sin archivos".into()));
    }
    Ok(manifest)
}

// ---- manifest v4: binario Steam3 (magic 0x16349781, version 4) ----
// Layout observable documentado (SteamKit Steam3Manifest): header de
// 68 bytes LE y mappings hasta consumir file_mapping_size bytes. Solo
// hace falta para -manifestfile locales viejos / depotcache historico;
// el CDN sirve v5 cuando se pide /5/.

struct BinReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> BinReader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|e| *e <= self.buf.len())
            .ok_or_else(|| Error::Manifest(format!("v4 truncado en offset {}", self.pos)))?;
        let out = &self.buf[self.pos..end];
        self.pos = end;
        Ok(out)
    }
    fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, Error> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn cstr(&mut self) -> Result<String, Error> {
        const MAX_FILENAME: usize = 32 * 1024;
        let rest = &self.buf[self.pos..];
        let nul = rest
            .iter()
            .take(MAX_FILENAME + 1)
            .position(|b| *b == 0)
            .ok_or_else(|| Error::Manifest("v4 filename sin NUL o demasiado largo".into()))?;
        let raw = self.take(nul + 1)?;
        String::from_utf8(raw[..nul].to_vec())
            .map_err(|_| Error::Manifest("v4 filename no es UTF-8".into()))
    }
    fn sha20(&mut self) -> Result<Option<[u8; 20]>, Error> {
        let raw = self.take(20)?;
        if raw.iter().all(|b| *b == 0) {
            return Ok(None);
        }
        let mut out = [0u8; 20];
        out.copy_from_slice(raw);
        Ok(Some(out))
    }
}

pub fn parse_manifest_v4(data: &[u8]) -> Result<Manifest, Error> {
    let mut r = BinReader { buf: data, pos: 0 };
    let magic = r.u32()?;
    if magic != MAGIC_V4 {
        return Err(Error::Manifest(format!("magic v4 invalido {magic:#010x}")));
    }
    let version = r.u32()?;
    if version != 4 {
        return Err(Error::Manifest(format!(
            "version de manifest binario no soportada: {version} (solo 4)"
        )));
    }
    let mut manifest = Manifest {
        format_version: 4,
        ..Default::default()
    };
    manifest.depot_id = r.u32()?;
    manifest.gid = r.u64()?;
    manifest.creation_time = r.u32()?;
    manifest.filenames_encrypted = r.u32()? != 0;
    manifest.cb_disk_original = r.u64()?;
    manifest.cb_disk_compressed = r.u64()?;
    manifest.unique_chunks = r.u32()?; // chunk_count del header
    let file_entry_count = r.u32()? as usize;
    let file_mapping_size = r.u32()? as usize;
    manifest.crc_encrypted = r.u32()?;
    manifest.crc_clear = r.u32()?;
    let _flags = r.u32()?;
    // Header = 68 bytes; la zona de mappings debe caber en el buffer.
    let mappings_start = r.pos;
    let mappings_end = mappings_start
        .checked_add(file_mapping_size)
        .filter(|e| *e <= data.len())
        .ok_or_else(|| Error::Manifest("v4 file_mapping_size fuera de rango".into()))?;
    while r.pos < mappings_end {
        let filename = r.cstr()?;
        let size = r.u64()?;
        let flags = r.u32()?;
        let sha_content = r.sha20()?;
        let sha_filename = r.sha20()?;
        let num_chunks = r.u32()? as usize;
        // Cada chunk ocupa 40 bytes: tope derivado del resto de la zona.
        if num_chunks > mappings_end.saturating_sub(r.pos) / 40 {
            return Err(Error::Manifest(format!(
                "v4 num_chunks {num_chunks} no cabe en la zona de mappings"
            )));
        }
        let mut chunks = Vec::with_capacity(num_chunks);
        for _ in 0..num_chunks {
            let sha_raw = r.take(20)?;
            let mut sha = [0u8; 20];
            sha.copy_from_slice(sha_raw);
            let crc = r.u32()?;
            let offset = r.u64()?;
            let cb_original = r.u32()?;
            let cb_compressed = r.u32()?;
            chunks.push(ChunkData {
                sha,
                crc,
                offset,
                cb_original,
                cb_compressed,
            });
        }
        if r.pos > mappings_end {
            return Err(Error::Manifest(
                "v4 mapping se pasa de file_mapping_size".into(),
            ));
        }
        manifest.files.push(FileMapping {
            filename,
            size,
            flags,
            sha_filename,
            sha_content,
            chunks,
            // v4 no trae linktarget: un symlink lleva el target como
            // contenido (chunk); el motor lo resuelve al descargar.
            linktarget: None,
        });
    }
    if r.pos != mappings_end {
        return Err(Error::Manifest(
            "v4 mappings no consumen exactamente file_mapping_size".into(),
        ));
    }
    if file_entry_count != 0 && manifest.files.len() != file_entry_count {
        return Err(Error::Manifest(format!(
            "v4 file_entry_count {file_entry_count} != mappings {}",
            manifest.files.len()
        )));
    }
    if manifest.files.is_empty() {
        return Err(Error::Manifest("manifest v4 sin archivos".into()));
    }
    Ok(manifest)
}

/// Desenvuelve el zip de una entrada en el que el CDN sirve el manifest
/// (stored o deflate). Sin zip, devuelve los bytes tal cual.
pub fn unwrap_manifest_container(data: &[u8]) -> Result<Vec<u8>, Error> {
    const MAX_MANIFEST_BYTES: usize = 64 * 1024 * 1024;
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

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn parse_hex_key(s: &str) -> Result<[u8; 32], Error> {
    let s = s.trim();
    if s.len() != 64 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(Error::Config(
            "depot key debe ser hex de 64 caracteres (32 bytes)".into(),
        ));
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16)
            .map_err(|_| Error::Config("depot key hex invalida".into()))?;
    }
    Ok(out)
}

/// Archivo `-depotkeys`: una linea `depotId;hexKey` por depot.
pub fn parse_depotkeys(text: &str) -> Result<Vec<(u32, [u8; 32])>, Error> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (id, key) = line
            .split_once(';')
            .ok_or_else(|| Error::Config(format!("depotkeys linea {} sin ';'", n + 1)))?;
        let id: u32 = id
            .trim()
            .parse()
            .map_err(|_| Error::Config(format!("depotkeys linea {}: depot id invalido", n + 1)))?;
        out.push((id, parse_hex_key(key)?));
    }
    Ok(out)
}
