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
pub const MAGIC_END: u32 = 0xD64B_F064;

/// Flags de archivo del manifest (bits observables del formato).
pub mod flags {
    pub const EXECUTABLE: u32 = 32;
    pub const DIRECTORY: u32 = 64;
    pub const SYMLINK: u32 = 512;
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChunkData {
    pub sha: [u8; 20],
    pub crc: u32,
    pub offset: u64,
    pub cb_original: u32,
    pub cb_compressed: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileMapping {
    pub filename: String,
    pub size: u64,
    pub flags: u32,
    pub sha_content: Option<[u8; 20]>,
    pub chunks: Vec<ChunkData>,
    pub linktarget: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Manifest {
    pub depot_id: u32,
    pub gid: u64,
    pub filenames_encrypted: bool,
    pub files: Vec<FileMapping>,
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
            (5, 2) => {
                let sha = r.bytes()?;
                if sha.len() == 20 {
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
            (4, 0) => manifest.filenames_encrypted = r.varint()? != 0,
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
    if !matches!(
        first_magic,
        MAGIC_PAYLOAD
            | MAGIC_PAYLOAD_LEGACY
            | MAGIC_METADATA
            | MAGIC_METADATA_LEGACY
            | MAGIC_SIGNATURE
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
        if magic == MAGIC_END {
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
            other => {
                return Err(Error::Manifest(format!(
                    "magic de seccion desconocido {other:#010x}"
                )))
            }
        }
        pos = end;
        section_index += 1;
    }
    if manifest.files.is_empty() {
        return Err(Error::Manifest("manifest sin archivos".into()));
    }
    Ok(manifest)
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
