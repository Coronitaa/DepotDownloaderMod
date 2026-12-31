//! Fixtures delta / manifest v4 / magics: servidor HTTP local que cuenta
//! requests por SHA, manifests sintéticos con SHA-1 reales de chunk (el
//! reuso se verifica por SHA-1 del rango en disco). Sin red externa.

use depotdownloader_mod::chunk::adler32_zero_seed;
use depotdownloader_mod::delta::{
    diff_manifests, load_installed_manifest, load_installed_record, load_previous_manifest_file,
};
use depotdownloader_mod::engine::{download, CancelToken, DownloadRequest, ProgressEvent};
use depotdownloader_mod::manifest::{flags, parse_manifest, ChunkData, FileMapping, Manifest};
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

// ---- chunks con sha real ----
#[derive(Clone)]
struct C {
    sha: [u8; 20],
    plain: Vec<u8>,
}
fn chunk(seed: u8, size: usize) -> C {
    let plain: Vec<u8> = (0..size)
        .map(|j| ((seed as usize * 31 + j * 7) % 251) as u8)
        .collect();
    C {
        sha: Sha1::digest(&plain).into(),
        plain,
    }
}
fn chunk_data(c: &C, offset: u64) -> ChunkData {
    ChunkData {
        sha: c.sha,
        crc: adler32_zero_seed(&c.plain),
        offset,
        cb_original: c.plain.len() as u32,
        cb_compressed: c.plain.len() as u32,
    }
}
fn file(name: &str, chunks: &[&C]) -> FileMapping {
    let mut offset = 0u64;
    let mut datas = Vec::new();
    let mut content = Vec::new();
    for c in chunks {
        datas.push(chunk_data(c, offset));
        offset += c.plain.len() as u64;
        content.extend_from_slice(&c.plain);
    }
    FileMapping {
        filename: name.into(),
        size: offset,
        flags: 0,
        sha_filename: Some(Sha1::digest(name.as_bytes()).into()),
        sha_content: Some(Sha1::digest(&content).into()),
        chunks: datas,
        linktarget: None,
    }
}
fn dir(name: &str) -> FileMapping {
    FileMapping {
        filename: name.into(),
        size: 0,
        flags: flags::DIRECTORY,
        sha_filename: None,
        sha_content: None,
        chunks: vec![],
        linktarget: None,
    }
}
fn manifest(gid: u64, files: Vec<FileMapping>) -> Manifest {
    Manifest {
        depot_id: 481,
        gid,
        files,
        ..Default::default()
    }
}

// ---- servidor que cuenta requests ----
struct Server {
    base: String,
    counts: Arc<Mutex<HashMap<String, usize>>>,
    stop: Arc<AtomicBool>,
}
impl Server {
    fn total(&self) -> usize {
        self.counts.lock().unwrap().values().sum()
    }
    fn reset(&self) {
        self.counts.lock().unwrap().clear();
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}
fn serve(chunks: Vec<C>) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let counts = Arc::new(Mutex::new(HashMap::new()));
    let counts2 = counts.clone();
    let chunks = Arc::new(chunks);
    std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        while !stop2.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let chunks = chunks.clone();
                    let counts = counts2.clone();
                    std::thread::spawn(move || {
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        let sha_hex = req
                            .split_whitespace()
                            .nth(1)
                            .and_then(|p| p.rsplit('/').next())
                            .unwrap_or("")
                            .to_string();
                        *counts.lock().unwrap().entry(sha_hex.clone()).or_insert(0) += 1;
                        match chunks
                            .iter()
                            .find(|c| depotdownloader_mod::manifest::hex(&c.sha) == sha_hex)
                        {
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
    Server {
        base: format!("http://127.0.0.1:{port}"),
        counts,
        stop,
    }
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("ddm-delta-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn request(
    manifest: Manifest,
    previous: Option<Manifest>,
    out: &std::path::Path,
    cdn: &str,
) -> DownloadRequest {
    DownloadRequest {
        app_id: 480,
        manifest,
        output_dir: out.to_path_buf(),
        max_concurrent: 4,
        cdn_base: cdn.into(),
        previous,
        ..Default::default()
    }
}

#[test]
fn delta_sin_cambios_cero_descarga_y_registro() {
    let a = chunk(1, 1000);
    let b = chunk(2, 1000);
    let server = serve(vec![a.clone(), b.clone()]);
    let out = temp_dir("sin-cambios");
    let v1 = manifest(100, vec![file("game.bin", &[&a, &b])]);
    let report = download(
        &request(v1.clone(), None, &out, &server.base),
        &CancelToken::new(),
        &|_| {},
    )
    .unwrap();
    assert_eq!(report.chunks_downloaded, 2);
    // Registro: puntero + manifest persistido tras éxito.
    assert_eq!(load_installed_record(&out, 481).unwrap().gid, 100);
    assert_eq!(load_installed_manifest(&out, 481).unwrap().gid, 100);
    let mtime = std::fs::metadata(out.join("game.bin"))
        .unwrap()
        .modified()
        .unwrap();

    server.reset();
    let v2 = manifest(200, vec![file("game.bin", &[&a, &b])]);
    let report = download(
        &request(v2, Some(v1), &out, &server.base),
        &CancelToken::new(),
        &|_| {},
    )
    .unwrap();
    assert_eq!(server.total(), 0, "sin cambios: 0 requests");
    assert_eq!(report.chunks_downloaded, 0);
    assert_eq!(report.chunks_reused_delta, 2);
    assert_eq!(report.bytes_saved, 2000);
    assert_eq!(report.files_unchanged, 1);
    assert!(report.delta_used);
    assert_eq!(report.previous_gid, Some(100));
    assert_eq!(
        std::fs::metadata(out.join("game.bin"))
            .unwrap()
            .modified()
            .unwrap(),
        mtime,
        "archivo sin cambios no se toca"
    );
    assert_eq!(load_installed_record(&out, 481).unwrap().gid, 200);
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn delta_cambiado_nuevo_borrado_y_usuario_intacto() {
    let a = chunk(1, 1000);
    let b = chunk(2, 1000);
    let b2 = chunk(3, 1000);
    let c = chunk(4, 500);
    let server = serve(vec![a.clone(), b.clone(), b2.clone(), c.clone()]);
    let out = temp_dir("cambiado");
    let v1 = manifest(
        100,
        vec![
            file("game.bin", &[&a, &b]),
            dir("old"),
            file("old/gone.txt", &[&c]),
        ],
    );
    download(
        &request(v1.clone(), None, &out, &server.base),
        &CancelToken::new(),
        &|_| {},
    )
    .unwrap();
    std::fs::write(out.join("old/mio.txt"), b"del usuario").unwrap();
    std::fs::write(out.join("suelto.txt"), b"tambien mio").unwrap();

    server.reset();
    // game.bin cambia 1 de 2 chunks; old/gone.txt desaparece; nuevo.txt entra.
    let v2 = manifest(
        200,
        vec![file("game.bin", &[&a, &b2]), file("nuevo.txt", &[&c])],
    );
    let report = download(
        &request(v2, Some(v1), &out, &server.base),
        &CancelToken::new(),
        &|_| {},
    )
    .unwrap();
    // Solo b2 se descarga: a reusado en destino, c reusado cruzado
    // desde old/gone.txt a nuevo.txt por staging.
    assert_eq!(server.total(), 1);
    assert_eq!(report.chunks_downloaded, 1);
    assert_eq!(report.files_changed, 1);
    assert_eq!(report.files_added, 1);
    assert!(report.files_removed >= 1);
    let mut expected = a.plain.clone();
    expected.extend_from_slice(&b2.plain);
    assert_eq!(std::fs::read(out.join("game.bin")).unwrap(), expected);
    assert_eq!(std::fs::read(out.join("nuevo.txt")).unwrap(), c.plain);
    assert!(!out.join("old/gone.txt").exists(), "obsoleto borrado");
    assert_eq!(
        std::fs::read(out.join("old/mio.txt")).unwrap(),
        b"del usuario",
        "archivo del usuario intacto (y su dir no se poda)"
    );
    assert!(out.join("suelto.txt").exists());
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn delta_chunk_movido_y_directorio_vacio_podado() {
    let a = chunk(1, 800);
    let b = chunk(2, 800);
    let server = serve(vec![a.clone(), b.clone()]);
    let out = temp_dir("movido");
    let v1 = manifest(
        100,
        vec![
            file("game.bin", &[&a, &b]),
            dir("vacio"),
            file("vacio/x.bin", &[&a]),
        ],
    );
    download(
        &request(v1.clone(), None, &out, &server.base),
        &CancelToken::new(),
        &|_| {},
    )
    .unwrap();
    server.reset();
    // Chunks intercambian offset; vacio/ desaparece entero.
    let v2 = manifest(200, vec![file("game.bin", &[&b, &a])]);
    let report = download(
        &request(v2, Some(v1), &out, &server.base),
        &CancelToken::new(),
        &|_| {},
    )
    .unwrap();
    assert_eq!(server.total(), 0, "chunk movido: copia cruzada, 0 descarga");
    let mut expected = b.plain.clone();
    expected.extend_from_slice(&a.plain);
    assert_eq!(std::fs::read(out.join("game.bin")).unwrap(), expected);
    assert!(!out.join("vacio").exists(), "directorio vacío podado");
    assert!(report.files_removed >= 2);
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn delta_reuso_corrupto_se_descarga() {
    let a = chunk(1, 1000);
    let b = chunk(2, 1000);
    let server = serve(vec![a.clone(), b.clone()]);
    let out = temp_dir("corrupto");
    let v1 = manifest(100, vec![file("game.bin", &[&a, &b])]);
    download(
        &request(v1.clone(), None, &out, &server.base),
        &CancelToken::new(),
        &|_| {},
    )
    .unwrap();
    // Corromper un byte del primer chunk en disco.
    let mut data = std::fs::read(out.join("game.bin")).unwrap();
    data[0] ^= 0xff;
    std::fs::write(out.join("game.bin"), &data).unwrap();

    server.reset();
    let v2 = manifest(200, vec![file("game.bin", &[&a, &b])]);
    let report = download(
        &request(v2, Some(v1), &out, &server.base),
        &CancelToken::new(),
        &|_| {},
    )
    .unwrap();
    assert_eq!(server.total(), 1, "solo el chunk corrupto se re-descarga");
    assert_eq!(report.chunks_downloaded, 1);
    let mut expected = a.plain.clone();
    expected.extend_from_slice(&b.plain);
    assert_eq!(std::fs::read(out.join("game.bin")).unwrap(), expected);
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn sin_manifest_anterior_reusa_en_destino_sin_borrar() {
    let a = chunk(1, 1000);
    let server = serve(vec![a.clone()]);
    let out = temp_dir("ajena");
    // Instalación ajena (sin registro nuestro): archivo ya en destino.
    std::fs::write(out.join("game.bin"), &a.plain).unwrap();
    std::fs::write(out.join("viejo.txt"), b"de otra instalacion").unwrap();
    let v = manifest(300, vec![file("game.bin", &[&a])]);
    let report = download(
        &request(v, None, &out, &server.base),
        &CancelToken::new(),
        &|_| {},
    )
    .unwrap();
    assert_eq!(server.total(), 0, "reuso verificando en destino");
    assert_eq!(report.chunks_reused_delta, 1);
    assert!(!report.delta_used);
    assert!(
        out.join("viejo.txt").exists(),
        "sin manifest anterior no se borra nada"
    );
    assert_eq!(load_installed_record(&out, 481).unwrap().gid, 300);
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn delta_cancel_en_copia_y_resume() {
    let a = chunk(1, 800);
    let b = chunk(2, 800);
    let c = chunk(3, 800);
    let server = serve(vec![a.clone(), b.clone(), c.clone()]);
    let out = temp_dir("cancel-copia");
    let v1 = manifest(100, vec![file("uno.bin", &[&a, &b, &c])]);
    download(
        &request(v1.clone(), None, &out, &server.base),
        &CancelToken::new(),
        &|_| {},
    )
    .unwrap();
    server.reset();
    // Todos los chunks se mueven a otro archivo: copia cruzada por staging.
    let v2 = manifest(200, vec![file("dos.bin", &[&c, &b, &a])]);
    let cancel = CancelToken::new();
    let cancel2 = cancel.clone();
    let req = request(v2.clone(), Some(v1.clone()), &out, &server.base);
    let err = download(&req, &cancel, &move |e| {
        if let ProgressEvent::DeltaReuse { .. } = e {
            cancel2.cancel();
        }
    })
    .unwrap_err();
    assert!(matches!(err, depotdownloader_mod::Error::Cancelled));
    assert_eq!(
        load_installed_record(&out, 481).unwrap().gid,
        100,
        "puntero sigue en el gid viejo tras cancelar"
    );
    // Resume: completa sin descargar (staging + fuentes intactas).
    let report = download(&req, &CancelToken::new(), &|_| {}).unwrap();
    assert_eq!(server.total(), 0);
    assert_eq!(report.chunks_downloaded, 0);
    let mut expected = c.plain.clone();
    expected.extend_from_slice(&b.plain);
    expected.extend_from_slice(&a.plain);
    assert_eq!(std::fs::read(out.join("dos.bin")).unwrap(), expected);
    assert!(
        !out.join("uno.bin").exists(),
        "obsoleto borrado al completar"
    );
    assert_eq!(load_installed_record(&out, 481).unwrap().gid, 200);
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn diff_puro_y_colision_de_nombres() {
    let a = chunk(1, 100);
    let b = chunk(2, 100);
    let old = manifest(
        1,
        vec![
            file("a.bin", &[&a]),
            file("b.bin", &[&b]),
            file("c.bin", &[&a]),
        ],
    );
    let new = manifest(
        2,
        vec![
            file("a.bin", &[&a]),
            file("b.bin", &[&a]),
            file("d.bin", &[&b]),
        ],
    );
    let diff = diff_manifests(&old, &new).unwrap();
    assert_eq!(diff.unchanged, vec![0]);
    assert_eq!(diff.changed, vec![1]);
    assert_eq!(diff.added, vec![2]);
    assert_eq!(diff.removed, vec![2]);
    assert!(diff.renamed.is_empty());
    assert_eq!(diff.chunks_total, 2);
    assert_eq!(diff.chunks_reusable, 2);
    assert_eq!(diff.bytes_reusable, 200);

    // Rename: mismo contenido, nombre distinto.
    let old_r = manifest(1, vec![file("viejo.bin", &[&a])]);
    let new_r = manifest(2, vec![file("nuevo.bin", &[&a])]);
    assert_eq!(
        diff_manifests(&old_r, &new_r).unwrap().renamed,
        vec![(0, 0)]
    );

    let colision = manifest(3, vec![file("A.txt", &[&a]), file("a.txt", &[&b])]);
    assert!(diff_manifests(&old, &colision).is_err());
}

// ---- manifest v5 magics/metadata y v4 binario ----

fn varint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let mut byte = (v & 0x7f) as u8;
        v >>= 7;
        if v > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            break;
        }
    }
}
fn fv(field: u32, v: u64, out: &mut Vec<u8>) {
    varint((field as u64) << 3, out);
    varint(v, out);
}
fn fb(field: u32, data: &[u8], out: &mut Vec<u8>) {
    varint(((field as u64) << 3) | 2, out);
    varint(data.len() as u64, out);
    out.extend_from_slice(data);
}
fn section(magic: u32, payload: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(&magic.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
}

fn build_v5(end_magic: u32, unknown: bool) -> Vec<u8> {
    let a = chunk(1, 100);
    let mut chunk_pb = Vec::new();
    fb(1, &a.sha, &mut chunk_pb);
    varint((2 << 3) | 5, &mut chunk_pb);
    chunk_pb.extend_from_slice(&adler32_zero_seed(&a.plain).to_le_bytes());
    fv(3, 0, &mut chunk_pb);
    fv(4, 100, &mut chunk_pb);
    fv(5, 90, &mut chunk_pb);
    let sha_filename: [u8; 20] = Sha1::digest(b"game.bin").into();
    let sha_content: [u8; 20] = Sha1::digest(&a.plain).into();
    let mut file_pb = Vec::new();
    fb(1, b"game.bin", &mut file_pb);
    fv(2, 100, &mut file_pb);
    fv(3, 0, &mut file_pb);
    fb(4, &sha_filename, &mut file_pb);
    fb(5, &sha_content, &mut file_pb);
    fb(6, &chunk_pb, &mut file_pb);
    let mut payload = Vec::new();
    fb(1, &file_pb, &mut payload);
    let mut metadata = Vec::new();
    fv(1, 481, &mut metadata);
    fv(2, 12345, &mut metadata);
    fv(3, 1700000000, &mut metadata);
    fv(4, 0, &mut metadata);
    fv(5, 100, &mut metadata);
    fv(6, 90, &mut metadata);
    fv(7, 1, &mut metadata);
    fv(8, 111, &mut metadata);
    fv(9, 222, &mut metadata);
    let mut out = Vec::new();
    section(0x71F6_17D0, &payload, &mut out);
    if unknown {
        section(0xDEAD_BEEF, &[1, 2, 3, 4], &mut out);
    }
    section(0x1F48_12BE, &metadata, &mut out);
    section(0x1B81_B817, &[0x0a, 0x04, 1, 2, 3, 4], &mut out);
    out.extend_from_slice(&end_magic.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out
}

#[test]
fn v5_magic_fin_real_viejo_desconocida_y_metadata() {
    for end in [0x32C4_15ABu32, 0xD64B_F064] {
        let m = parse_manifest(&build_v5(end, true)).unwrap();
        assert_eq!(m.format_version, 5);
        assert_eq!(m.depot_id, 481);
        assert_eq!(m.gid, 12345);
        assert_eq!(m.creation_time, 1700000000);
        assert_eq!(m.cb_disk_original, 100);
        assert_eq!(m.cb_disk_compressed, 90);
        assert_eq!(m.unique_chunks, 1);
        assert_eq!(m.crc_encrypted, 111);
        assert_eq!(m.crc_clear, 222);
        assert_eq!(m.unknown_sections, 1);
        assert_eq!(
            m.files[0].sha_filename,
            Some(Sha1::digest(b"game.bin").into())
        );
        assert!(m.files[0].sha_content.is_some());
    }
}

fn build_v4(version: u32) -> Vec<u8> {
    let a = chunk(1, 100);
    let b = chunk(2, 50);
    let mut mappings = Vec::new();
    // game.bin con 2 chunks
    mappings.extend_from_slice(b"game.bin\0");
    mappings.extend_from_slice(&150u64.to_le_bytes());
    mappings.extend_from_slice(&0u32.to_le_bytes());
    let content: Vec<u8> = [a.plain.clone(), b.plain.clone()].concat();
    mappings.extend_from_slice(&Sha1::digest(&content));
    mappings.extend_from_slice(&Sha1::digest(b"game.bin"));
    mappings.extend_from_slice(&2u32.to_le_bytes());
    for (c, offset) in [(&a, 0u64), (&b, 100u64)] {
        mappings.extend_from_slice(&c.sha);
        mappings.extend_from_slice(&adler32_zero_seed(&c.plain).to_le_bytes());
        mappings.extend_from_slice(&offset.to_le_bytes());
        mappings.extend_from_slice(&(c.plain.len() as u32).to_le_bytes());
        mappings.extend_from_slice(&(c.plain.len() as u32).to_le_bytes());
    }
    // directorio
    mappings.extend_from_slice(b"data\0");
    mappings.extend_from_slice(&0u64.to_le_bytes());
    mappings.extend_from_slice(&flags::DIRECTORY.to_le_bytes());
    mappings.extend_from_slice(&[0u8; 20]);
    mappings.extend_from_slice(&Sha1::digest(b"data"));
    mappings.extend_from_slice(&0u32.to_le_bytes());
    // symlink sin linktarget: target como chunk
    let target = chunk(9, 8);
    mappings.extend_from_slice(b"link\0");
    mappings.extend_from_slice(&8u64.to_le_bytes());
    mappings.extend_from_slice(&flags::SYMLINK.to_le_bytes());
    mappings.extend_from_slice(&Sha1::digest(&target.plain));
    mappings.extend_from_slice(&Sha1::digest(b"link"));
    mappings.extend_from_slice(&1u32.to_le_bytes());
    mappings.extend_from_slice(&target.sha);
    mappings.extend_from_slice(&adler32_zero_seed(&target.plain).to_le_bytes());
    mappings.extend_from_slice(&0u64.to_le_bytes());
    mappings.extend_from_slice(&8u32.to_le_bytes());
    mappings.extend_from_slice(&8u32.to_le_bytes());

    let mut out = Vec::new();
    out.extend_from_slice(&0x1634_9781u32.to_le_bytes());
    out.extend_from_slice(&version.to_le_bytes());
    out.extend_from_slice(&481u32.to_le_bytes());
    out.extend_from_slice(&12345u64.to_le_bytes());
    out.extend_from_slice(&1700000000u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // filenames_encrypted
    out.extend_from_slice(&158u64.to_le_bytes());
    out.extend_from_slice(&158u64.to_le_bytes());
    out.extend_from_slice(&3u32.to_le_bytes()); // chunk_count
    out.extend_from_slice(&3u32.to_le_bytes()); // file_entry_count
    out.extend_from_slice(&(mappings.len() as u32).to_le_bytes());
    out.extend_from_slice(&111u32.to_le_bytes());
    out.extend_from_slice(&222u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // flags
    assert_eq!(out.len(), 68);
    out.extend_from_slice(&mappings);
    out
}

#[test]
fn v4_parse_equivalencia_y_errores() {
    let m = parse_manifest(&build_v4(4)).unwrap();
    assert_eq!(m.format_version, 4);
    assert_eq!(m.depot_id, 481);
    assert_eq!(m.gid, 12345);
    assert_eq!(m.creation_time, 1700000000);
    assert_eq!(m.cb_disk_original, 158);
    assert_eq!(m.unique_chunks, 3);
    assert_eq!(m.crc_encrypted, 111);
    assert_eq!(m.files.len(), 3);
    assert_eq!(m.files[0].filename, "game.bin");
    assert_eq!(m.files[0].size, 150);
    assert_eq!(m.files[0].chunks.len(), 2);
    assert_eq!(m.files[0].chunks[1].offset, 100);
    assert_eq!(
        m.files[0].sha_filename,
        Some(Sha1::digest(b"game.bin").into())
    );
    assert_eq!(m.files[1].flags, flags::DIRECTORY);
    assert_eq!(m.files[1].sha_content, None);
    assert_eq!(m.files[2].flags, flags::SYMLINK);
    assert_eq!(m.files[2].linktarget, None);

    // Versiones no soportadas y truncados: error, no panic.
    assert!(parse_manifest(&build_v4(3)).is_err());
    assert!(parse_manifest(&build_v4(5)).is_err());
    let full = build_v4(4);
    assert!(parse_manifest(&full[..full.len() - 10]).is_err());
    let mut exagerado = build_v4(4);
    exagerado[52..56].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(parse_manifest(&exagerado).is_err());
}

#[test]
fn v4_equivalente_a_v5_mismo_contenido() {
    // El mismo game.bin en v4 y v5: archivos/chunks equivalentes.
    let v4 = parse_manifest(&build_v4(4)).unwrap();
    let v5 = parse_manifest(&build_v5(0x32C4_15AB, false)).unwrap();
    assert_eq!(v4.files[0].filename, v5.files[0].filename);
    assert_eq!(v4.files[0].sha_filename, v5.files[0].sha_filename);
    assert_eq!(v4.files[0].chunks[0].sha, v5.files[0].chunks[0].sha);
    assert_eq!(v4.depot_id, v5.depot_id);
    assert_eq!(v4.gid, v5.gid);
}

#[cfg(unix)]
#[test]
fn symlink_v4_target_como_chunk_y_cambio_de_tipo() {
    let target_plain = b"game.bin".to_vec();
    let target = C {
        sha: Sha1::digest(&target_plain).into(),
        plain: target_plain,
    };
    let a = chunk(1, 100);
    let server = serve(vec![a.clone(), target.clone()]);
    let out = temp_dir("symlink-v4");
    // v1: "cosa" es archivo regular.
    let v1 = manifest(100, vec![file("game.bin", &[&a]), file("cosa", &[&a])]);
    download(
        &request(v1.clone(), None, &out, &server.base),
        &CancelToken::new(),
        &|_| {},
    )
    .unwrap();
    // v2: "cosa" pasa a directorio y aparece symlink estilo v4.
    let mut link = file("link", &[&target]);
    link.flags = flags::SYMLINK;
    link.linktarget = None;
    let v2 = manifest(200, vec![file("game.bin", &[&a]), dir("cosa"), link]);
    download(
        &request(v2, Some(v1), &out, &server.base),
        &CancelToken::new(),
        &|_| {},
    )
    .unwrap();
    assert!(out.join("cosa").is_dir(), "archivo -> directorio");
    assert_eq!(
        std::fs::read_link(out.join("link")).unwrap(),
        std::path::Path::new("game.bin"),
        "symlink v4 con target como chunk"
    );
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn previous_manifest_file_json_y_v4() {
    let out = temp_dir("previous-file");
    let a = chunk(1, 100);
    let server = serve(vec![a.clone()]);
    let v1 = manifest(100, vec![file("game.bin", &[&a])]);
    download(
        &request(v1, None, &out, &server.base),
        &CancelToken::new(),
        &|_| {},
    )
    .unwrap();
    // JSON guardado por el registro.
    let stored = out.join(".DepotDownloader").join("manifest-481-100.json");
    let loaded = load_previous_manifest_file(&stored).unwrap();
    assert_eq!(loaded.gid, 100);
    assert_eq!(loaded.files[0].filename, "game.bin");
    // .manifest v4 pelado.
    let v4_path = out.join("viejo.manifest");
    std::fs::write(&v4_path, build_v4(4)).unwrap();
    let loaded = load_previous_manifest_file(&v4_path).unwrap();
    assert_eq!(loaded.format_version, 4);
    assert_eq!(loaded.gid, 12345);
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn cli_branchpassword_rechazado_y_flags_delta() {
    let bad: Vec<String> = ["-app", "1", "-branch", "beta", "-branchpassword", "x"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let err = depotdownloader_mod::cli::parse_args(&bad).unwrap_err();
    assert!(err.to_string().contains("DDM_BRANCH_PASSWORD"), "{err}");

    let args: Vec<String> = [
        "-app",
        "480",
        "-previous-manifest",
        "prev.json",
        "-no-delta",
        "-no-delete",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let parsed = depotdownloader_mod::cli::parse_args(&args).unwrap();
    assert_eq!(parsed.previous_manifest.as_deref(), Some("prev.json"));
    assert!(parsed.no_delta && parsed.no_delete);
}
