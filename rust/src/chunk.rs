//! Descifrado y descompresion de chunks de depot, desde el formato
//! observable: AES-256 con IV cifrado en ECB al frente + payload CBC
//! (PKCS7), y contenedores `VSZa` (zstd), `VZa` (LZMA) y zip (`PK`).
//! Crypto siempre de crates auditados (RustCrypto), nunca propia.

use crate::Error;
use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyInit, KeyIvInit};
use sha1::{Digest, Sha1};
use std::io::Read;

type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;
type Aes256EcbDec = ecb::Decryptor<aes::Aes256>;

/// Descifra el esquema simetrico de Steam: primeros 16 bytes = IV cifrado
/// con AES-256-ECB bajo la depot key; el resto = AES-256-CBC/PKCS7.
pub fn symmetric_decrypt(data: &[u8], key: &[u8; 32]) -> Result<Vec<u8>, Error> {
    if data.len() < 32 || data.len() % 16 != 0 {
        return Err(Error::Chunk(format!(
            "payload cifrado de {} bytes no es multiplo de bloque valido",
            data.len()
        )));
    }
    let mut iv = [0u8; 16];
    iv.copy_from_slice(&data[..16]);
    Aes256EcbDec::new(key.into()).decrypt_block_mut((&mut iv).into());
    let mut buf = data[16..].to_vec();
    let plain = Aes256CbcDec::new(key.into(), (&iv).into())
        .decrypt_padded_mut::<Pkcs7>(&mut buf)
        .map_err(|_| Error::Chunk("descifrado CBC fallo (key incorrecta?)".into()))?;
    Ok(plain.to_vec())
}

/// Descifra un filename de manifest cifrado (base64 del esquema anterior,
/// resultado terminado en NUL). El base64 puede venir con saltos de linea.
pub fn decrypt_filename(encoded: &str, key: &[u8; 32]) -> Result<String, Error> {
    let compact: String = encoded.chars().filter(|c| !c.is_whitespace()).collect();
    let raw = base64_decode(&compact)?;
    let plain = symmetric_decrypt(&raw, key)?;
    let end = plain.iter().position(|b| *b == 0).unwrap_or(plain.len());
    String::from_utf8(plain[..end].to_vec())
        .map_err(|_| Error::Chunk("filename descifrado no es UTF-8".into()))
}

fn base64_decode(s: &str) -> Result<Vec<u8>, Error> {
    fn val(c: u8) -> Result<u32, Error> {
        match c {
            b'A'..=b'Z' => Ok((c - b'A') as u32),
            b'a'..=b'z' => Ok((c - b'a' + 26) as u32),
            b'0'..=b'9' => Ok((c - b'0' + 52) as u32),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(Error::Chunk("base64 invalido en filename".into())),
        }
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for group in bytes.chunks(4) {
        if group.len() < 2 {
            return Err(Error::Chunk("base64 truncado".into()));
        }
        let mut acc: u32 = 0;
        let mut pad = 0;
        for (i, &c) in group.iter().enumerate() {
            if c == b'=' {
                pad += 1;
            } else {
                acc |= val(c)? << (18 - 6 * i);
            }
        }
        out.push((acc >> 16) as u8);
        if pad < 2 && group.len() > 2 {
            out.push((acc >> 8) as u8);
        }
        if pad < 1 && group.len() > 3 {
            out.push(acc as u8);
        }
    }
    Ok(out)
}

/// Adler-32 con semilla cero, el checksum que el manifest guarda por chunk
/// (Steam no usa la semilla 1 del Adler estandar).
pub fn adler32_zero_seed(data: &[u8]) -> u32 {
    let (mut a, mut b) = (0u32, 0u32);
    for chunk in data.chunks(5552) {
        for &x in chunk {
            a += x as u32;
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

pub fn sha1_hex(data: &[u8]) -> String {
    let digest = Sha1::digest(data);
    crate::manifest::hex(&digest)
}

/// Descomprime el contenedor de un chunk ya descifrado.
/// Formatos observables:
/// - `VSZa` + crc32(4) + zstd + crc32(4) + orig_size u64 LE + `zsv`
/// - `VZa` + crc32(4) + props LZMA(5) + datos + crc32(4) + orig_size u32 LE + `zv`
/// - zip local (`PK\x03\x04`), metodo stored o deflate
/// - sin magic: bytes crudos (chunks sin comprimir / fixtures)
pub fn decompress_chunk(data: &[u8], expected_len: usize) -> Result<Vec<u8>, Error> {
    let out = if data.starts_with(b"VSZa") {
        if data.len() < 4 + 4 + 4 + 8 + 3 {
            return Err(Error::Chunk("contenedor VSZa truncado".into()));
        }
        let body = &data[8..data.len() - (4 + 8 + 3)];
        let mut decoder = ruzstd::decoding::StreamingDecoder::new(std::io::Cursor::new(body))
            .map_err(|e| Error::Chunk(format!("zstd init: {e:?}")))?;
        let mut out = Vec::with_capacity(expected_len);
        decoder
            .by_ref()
            .take(expected_len as u64 + 1)
            .read_to_end(&mut out)
            .map_err(|e| Error::Chunk(format!("zstd decode: {e}")))?;
        out
    } else if data.starts_with(b"VZa") {
        if data.len() < 3 + 4 + 5 + 4 + 4 + 2 {
            return Err(Error::Chunk("contenedor VZa truncado".into()));
        }
        let body = &data[7..data.len() - (4 + 4 + 2)];
        let mut out = Vec::with_capacity(expected_len);
        lzma_rs::lzma_decompress_with_options(
            &mut std::io::Cursor::new(body),
            &mut out,
            &lzma_rs::decompress::Options {
                unpacked_size: lzma_rs::decompress::UnpackedSize::UseProvided(Some(
                    expected_len as u64,
                )),
                ..Default::default()
            },
        )
        .map_err(|e| Error::Chunk(format!("lzma decode: {e:?}")))?;
        out
    } else if data.starts_with(b"PK\x03\x04") {
        decompress_zip_local(data, expected_len)?
    } else {
        data.to_vec()
    };
    if out.len() != expected_len {
        return Err(Error::Chunk(format!(
            "chunk descomprimido de {} bytes, esperado {expected_len}",
            out.len()
        )));
    }
    Ok(out)
}

fn decompress_zip_local(data: &[u8], expected_len: usize) -> Result<Vec<u8>, Error> {
    // Local file header zip: metodo en 8, nombre extra en 26/28.
    if data.len() < 30 {
        return Err(Error::Chunk("zip local truncado".into()));
    }
    let method = u16::from_le_bytes(data[8..10].try_into().unwrap());
    let name_len = u16::from_le_bytes(data[26..28].try_into().unwrap()) as usize;
    let extra_len = u16::from_le_bytes(data[28..30].try_into().unwrap()) as usize;
    let start = 30 + name_len + extra_len;
    if start > data.len() {
        return Err(Error::Chunk("zip local fuera de rango".into()));
    }
    let body = &data[start..];
    match method {
        0 => Ok(body[..expected_len.min(body.len())].to_vec()),
        8 => {
            let mut decoder = flate2::read::DeflateDecoder::new(body);
            let mut out = Vec::with_capacity(expected_len);
            decoder
                .by_ref()
                .take(expected_len as u64 + 1)
                .read_to_end(&mut out)
                .map_err(|e| Error::Chunk(format!("deflate decode: {e}")))?;
            Ok(out)
        }
        other => Err(Error::Chunk(format!("metodo zip no soportado {other}"))),
    }
}

/// Pipeline completo de un chunk descargado: descifrar si hay key,
/// descomprimir y verificar Adler (semilla cero) contra el manifest.
pub fn process_chunk(
    downloaded: &[u8],
    key: Option<&[u8; 32]>,
    expected_len: usize,
    expected_adler: u32,
) -> Result<Vec<u8>, Error> {
    let plain_container = match key {
        Some(key) => symmetric_decrypt(downloaded, key)?,
        None => downloaded.to_vec(),
    };
    let out = decompress_chunk(&plain_container, expected_len)?;
    if expected_adler != 0 && adler32_zero_seed(&out) != expected_adler {
        return Err(Error::Chunk(
            "checksum Adler del chunk no coincide con el manifest".into(),
        ));
    }
    Ok(out)
}
