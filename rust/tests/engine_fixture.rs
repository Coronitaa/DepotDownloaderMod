//! Tests de comportamiento contra fixture local: manifest sintetico en el
//! formato real (secciones + protobuf) y servidor HTTP local que sirve
//! chunks en `/depot/{id}/chunk/{sha}`. Sin red externa ni credenciales.

use depotdownloader_mod::chunk::{adler32_zero_seed, process_chunk};
use depotdownloader_mod::engine::{download, CancelToken, DownloadRequest, ProgressEvent};
use depotdownloader_mod::manifest::parse_manifest;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

// ---- encoder protobuf minimo para construir el fixture ----
fn varint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v > 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}
fn field_varint(field: u32, v: u64, out: &mut Vec<u8>) {
    varint(((field as u64) << 3) | 0, out);
    varint(v, out);
}
fn field_bytes(field: u32, data: &[u8], out: &mut Vec<u8>) {
    varint(((field as u64) << 3) | 2, out);
    varint(data.len() as u64, out);
    out.extend_from_slice(data);
}
fn field_fixed32(field: u32, v: u32, out: &mut Vec<u8>) {
    varint(((field as u64) << 3) | 5, out);
    out.extend_from_slice(&v.to_le_bytes());
}
fn section(magic: u32, payload: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(&magic.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
}

struct FixtureChunk {
    sha: [u8; 20],
    plain: Vec<u8>,
}

fn build_manifest(depot_id: u32, gid: u64, chunks: &[FixtureChunk]) -> Vec<u8> {
    let mut file = Vec::new();
    field_bytes(1, b"game.bin", &mut file);
    let total: u64 = chunks.iter().map(|c| c.plain.len() as u64).sum();
    field_varint(2, total, &mut file);
    let mut offset = 0u64;
    for c in chunks {
        let mut chunk = Vec::new();
        field_bytes(1, &c.sha, &mut chunk);
        field_fixed32(2, adler32_zero_seed(&c.plain), &mut chunk);
        field_varint(3, offset, &mut chunk);
        field_varint(4, c.plain.len() as u64, &mut chunk);
        field_varint(5, c.plain.len() as u64, &mut chunk);
        field_bytes(6, &chunk, &mut file);
        offset += c.plain.len() as u64;
    }
    let mut payload = Vec::new();
    field_bytes(1, &file, &mut payload);
    let mut metadata = Vec::new();
    field_varint(1, depot_id as u64, &mut metadata);
    field_varint(2, gid, &mut metadata);
    let mut out = Vec::new();
    section(0x71F6_17D0, &payload, &mut out); // magic real de payload
    section(0x1F48_12BE, &metadata, &mut out);
    section(0x1B81_B817, &[0x0a, 0x04, 1, 2, 3, 4], &mut out); // firma
    out.extend_from_slice(&0x32C4_15ABu32.to_le_bytes()); // magic de fin real
    out.extend_from_slice(&0u32.to_le_bytes());
    out
}

fn make_chunks(n: usize, size: usize) -> Vec<FixtureChunk> {
    (0..n)
        .map(|i| {
            let plain: Vec<u8> = (0..size).map(|j| ((i * 31 + j * 7) % 251) as u8).collect();
            let mut sha = [0u8; 20];
            sha[0] = i as u8;
            sha[1] = (i >> 8) as u8;
            FixtureChunk { sha, plain }
        })
        .collect()
}

/// Servidor HTTP fixture: sirve chunks crudos (sin cifrar) con delay opcional.
fn serve(chunks: Vec<FixtureChunk>, delay_ms: u64) -> (String, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let chunks = Arc::new(chunks);
    std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        while !stop2.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let chunks = chunks.clone();
                    std::thread::spawn(move || {
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        if delay_ms > 0 {
                            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                        }
                        let sha_hex = req
                            .split_whitespace()
                            .nth(1)
                            .and_then(|p| p.rsplit('/').next())
                            .unwrap_or("")
                            .to_string();
                        let found = chunks
                            .iter()
                            .find(|c| depotdownloader_mod::manifest::hex(&c.sha) == sha_hex);
                        match found {
                            Some(c) => {
                                let head = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    c.plain.len()
                                );
                                let _ = stream.write_all(head.as_bytes());
                                let _ = stream.write_all(&c.plain);
                            }
                            None => {
                                let _ = stream.write_all(
                                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
                                );
                            }
                        }
                    });
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
            }
        }
    });
    (format!("http://127.0.0.1:{port}"), stop)
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("ddm-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn manifest_parse_and_sizes() {
    let chunks = make_chunks(4, 1000);
    let manifest = parse_manifest(&build_manifest(481, 12345, &chunks)).unwrap();
    assert_eq!(manifest.depot_id, 481);
    assert_eq!(manifest.gid, 12345);
    assert_eq!(manifest.files.len(), 1);
    assert_eq!(manifest.chunk_count(), 4);
    assert_eq!(manifest.installed_bytes(), 4000);
    assert_eq!(manifest.download_bytes(), 4000);
}

#[test]
fn download_cancel_resume() {
    let chunks = make_chunks(32, 64 * 1024);
    let expected: Vec<u8> = chunks.iter().flat_map(|c| c.plain.clone()).collect();
    let manifest_bytes = build_manifest(481, 999, &chunks);
    let (cdn, stop) = serve(chunks, 60);
    let out = temp_dir("cancel-resume");

    // Cancelar a mitad.
    let cancel = CancelToken::new();
    let cancel2 = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(250));
        cancel2.cancel();
    });
    let request = DownloadRequest {
        app_id: 480,
        manifest: parse_manifest(&manifest_bytes).unwrap(),
        depot_key: None,
        output_dir: out.clone(),
        max_concurrent: 4,
        cdn_bases: Vec::new(),
        cdn_auth_token: None,
        cdn_base: cdn.clone(),
        validate: false,
        ..Default::default()
    };
    let err = download(&request, &cancel, &|_| {}).unwrap_err();
    assert!(
        matches!(err, depotdownloader_mod::Error::Cancelled),
        "{err}"
    );

    // Reanudar: completa y el contenido es exacto.
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let events2 = events.clone();
    let report = download(&request, &CancelToken::new(), &move |e| {
        if let ProgressEvent::Started { skipped_chunks, .. } = e {
            events2.lock().unwrap().push(skipped_chunks);
        }
    })
    .unwrap();
    assert!(report.chunks_skipped > 0, "resume debe reusar chunks");
    assert_eq!(report.chunks_downloaded + report.chunks_skipped, 32);
    assert_eq!(std::fs::read(out.join("game.bin")).unwrap(), expected);
    stop.store(true, Ordering::Relaxed);
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn encrypted_zstd_chunk_roundtrip() {
    use aes::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyInit, KeyIvInit};
    let key = [7u8; 32];
    let plain: Vec<u8> = (0..5000).map(|i| (i % 13) as u8).collect();
    // Contenedor VSZa con zstd.
    let compressed =
        ruzstd::encoding::compress_to_vec(&plain[..], ruzstd::encoding::CompressionLevel::Fastest);
    let mut container = Vec::new();
    container.extend_from_slice(b"VSZa");
    container.extend_from_slice(&0u32.to_le_bytes());
    container.extend_from_slice(&compressed);
    container.extend_from_slice(&0u32.to_le_bytes());
    container.extend_from_slice(&(plain.len() as u64).to_le_bytes());
    container.extend_from_slice(b"zsv");
    // Cifrar: IV en ECB + CBC/PKCS7.
    let iv = [3u8; 16];
    let mut iv_enc = iv;
    ecb::Encryptor::<aes::Aes256>::new((&key).into()).encrypt_block_mut((&mut iv_enc).into());
    let mut buf = vec![0u8; container.len() + 16];
    buf[..container.len()].copy_from_slice(&container);
    let cipher = cbc::Encryptor::<aes::Aes256>::new((&key).into(), (&iv).into())
        .encrypt_padded_mut::<Pkcs7>(&mut buf, container.len())
        .unwrap()
        .to_vec();
    let mut downloaded = iv_enc.to_vec();
    downloaded.extend_from_slice(&cipher);

    let out = process_chunk(
        &downloaded,
        Some(&key),
        plain.len(),
        adler32_zero_seed(&plain),
    )
    .unwrap();
    assert_eq!(out, plain);
    // Key incorrecta: error, nunca basura silenciosa.
    assert!(process_chunk(&downloaded, Some(&[9u8; 32]), plain.len(), 0).is_err());
}

#[test]
fn cli_parse_compatible_flags() {
    let args: Vec<String> = [
        "--depotdownloader",
        "-app",
        "730",
        "-depot",
        "731",
        "-manifest",
        "123",
        "-manifestfile",
        "m.manifest",
        "-depotkeys",
        "keys.txt",
        "-dir",
        "/games/cs2",
        "-max-downloads",
        "16",
        "-validate",
        "--json-progress",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let parsed = depotdownloader_mod::cli::parse_args(&args).unwrap();
    assert_eq!(parsed.app_id, Some(730));
    assert_eq!(parsed.depot_id, Some(731));
    assert_eq!(parsed.max_downloads, 16);
    assert!(parsed.validate && parsed.json_progress);
    // Password por argv: rechazado.
    let bad: Vec<String> = ["-app", "1", "-password", "x"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert!(depotdownloader_mod::cli::parse_args(&bad).is_err());
}
