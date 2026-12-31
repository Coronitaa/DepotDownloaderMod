//! Delta entre manifests: diff puro, persistencia del manifest instalado
//! y puntero `installed-{depot}.json`.
//!
//! El update es reuso de chunks por identidad (SHA-1 del chunk en claro),
//! no un parche binario. El registro se escribe solo tras una descarga
//! exitosa: primero `manifest-{depot}-{gid}.json` (nuestro `Manifest` ya
//! descifrado, nombres en claro: mismo nivel de exposición que los
//! archivos instalados) y último el puntero, que es lo que hace visible
//! al gid nuevo. Si el proceso muere antes, el puntero sigue en el gid
//! viejo y el próximo update reintenta desde ahí (los chunks ya bajados
//! se reusan igual por verificación en disco, ver `engine`).

use crate::manifest::{flags, parse_manifest, unwrap_manifest_container, Manifest};
use crate::Error;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Normaliza un filename de manifest para comparar identidad:
/// `\` -> `/`, sin `./` inicial ni `/` final. La clave de comparación
/// además va en minúsculas (filesystems case-insensitive de Windows).
pub fn normalize_filename(name: &str) -> String {
    let mut out = name.replace('\\', "/");
    while let Some(rest) = out.strip_prefix("./") {
        out = rest.to_string();
    }
    while out.len() > 1 && out.ends_with('/') {
        out.pop();
    }
    out
}

fn identity_key(name: &str) -> String {
    normalize_filename(name).to_lowercase()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReuseSource {
    /// Índice en `old.files`.
    pub file_idx: usize,
    pub offset: u64,
    pub cb_original: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ManifestDiff {
    /// Índices en `new.files`.
    pub added: Vec<usize>,
    /// Índices en `old.files`.
    pub removed: Vec<usize>,
    /// Índices en `new.files` idénticos al anterior (no se tocan).
    pub unchanged: Vec<usize>,
    /// Índices en `new.files` con mismo nombre y algo distinto.
    pub changed: Vec<usize>,
    /// (índice viejo, índice nuevo) con mismo sha_content+tamaño y nombre
    /// distinto. Informativo: el reuso global de chunks ya lo cubre.
    pub renamed: Vec<(usize, usize)>,
    /// sha de chunk -> ubicaciones viejas candidatas (archivos regulares).
    pub reuse_sources: HashMap<[u8; 20], Vec<ReuseSource>>,
    pub chunks_total: usize,
    /// Chunks únicos nuevos con fuente vieja del mismo tamaño.
    pub chunks_reusable: usize,
    pub bytes_reusable: u64,
}

fn file_unchanged(old: &crate::manifest::FileMapping, new: &crate::manifest::FileMapping) -> bool {
    if old.size != new.size || old.flags != new.flags {
        return false;
    }
    if old.linktarget != new.linktarget {
        return false;
    }
    if let (Some(a), Some(b)) = (old.sha_content, new.sha_content) {
        if a != b {
            return false;
        }
        // Mismo hash de contenido y tamaño: idéntico aunque la lista de
        // chunks viniera repartida distinto.
        return true;
    }
    // Sin sha_content en alguno: exigir la misma lista de chunks.
    old.chunks.len() == new.chunks.len()
        && old
            .chunks
            .iter()
            .zip(new.chunks.iter())
            .all(|(a, b)| a.sha == b.sha && a.offset == b.offset && a.cb_original == b.cb_original)
}

/// Diff puro entre el manifest instalado y el nuevo. No toca disco ni
/// decide confianza: solo candidatos de reuso; la verificación (SHA-1
/// del rango en disco) es del motor. Colisión de nombres tras normalizar
/// (p. ej. `A.txt` y `a.txt`) es error de manifest, no elección silenciosa.
pub fn diff_manifests(old: &Manifest, new: &Manifest) -> Result<ManifestDiff, Error> {
    let mut old_by_key: HashMap<String, usize> = HashMap::new();
    for (idx, file) in old.files.iter().enumerate() {
        let key = identity_key(&file.filename);
        if old_by_key.insert(key.clone(), idx).is_some() {
            return Err(Error::Manifest(format!(
                "manifest anterior con nombres en colision tras normalizar: {}",
                file.filename
            )));
        }
    }
    let mut new_keys: HashMap<String, usize> = HashMap::new();
    for (idx, file) in new.files.iter().enumerate() {
        let key = identity_key(&file.filename);
        if new_keys.insert(key, idx).is_some() {
            return Err(Error::Manifest(format!(
                "manifest con nombres en colision tras normalizar: {}",
                file.filename
            )));
        }
    }

    let mut diff = ManifestDiff::default();
    let mut matched_old: Vec<bool> = vec![false; old.files.len()];
    for (idx, file) in new.files.iter().enumerate() {
        match old_by_key.get(&identity_key(&file.filename)) {
            Some(&old_idx) => {
                matched_old[old_idx] = true;
                if file_unchanged(&old.files[old_idx], file) {
                    diff.unchanged.push(idx);
                } else {
                    diff.changed.push(idx);
                }
            }
            None => diff.added.push(idx),
        }
    }
    for (idx, matched) in matched_old.iter().enumerate() {
        if !matched {
            diff.removed.push(idx);
        }
    }

    // Renames informativos: removed+added con mismo sha_content y tamaño.
    for &old_idx in &diff.removed {
        let old_file = &old.files[old_idx];
        if let Some(sha) = old_file.sha_content {
            if let Some(&new_idx) = diff.added.iter().find(|&&i| {
                new.files[i].sha_content == Some(sha) && new.files[i].size == old_file.size
            }) {
                diff.renamed.push((old_idx, new_idx));
            }
        }
    }

    // Índice global de reuso sobre archivos viejos regulares.
    for (file_idx, file) in old.files.iter().enumerate() {
        if file.flags & (flags::DIRECTORY | flags::SYMLINK) != 0 {
            continue;
        }
        for chunk in &file.chunks {
            diff.reuse_sources
                .entry(chunk.sha)
                .or_default()
                .push(ReuseSource {
                    file_idx,
                    offset: chunk.offset,
                    cb_original: chunk.cb_original,
                });
        }
    }

    // Chunks únicos nuevos y cuántos tienen fuente vieja compatible.
    let mut seen: HashMap<[u8; 20], u32> = HashMap::new();
    for file in &new.files {
        for chunk in &file.chunks {
            seen.entry(chunk.sha).or_insert(chunk.cb_original);
        }
    }
    diff.chunks_total = seen.len();
    for (sha, cb_original) in &seen {
        if let Some(sources) = diff.reuse_sources.get(sha) {
            if sources.iter().any(|s| s.cb_original == *cb_original) {
                diff.chunks_reusable += 1;
                diff.bytes_reusable += *cb_original as u64;
            }
        }
    }
    Ok(diff)
}

// ---- persistencia del manifest instalado ----

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct InstalledRecord {
    pub schema: u32,
    pub depot_id: u32,
    pub gid: u64,
    #[serde(default)]
    pub branch: String,
    #[serde(default)]
    pub app_id: u32,
    /// Unix seconds al completar la descarga.
    pub finished_at: u64,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredManifest {
    schema: u32,
    manifest: Manifest,
}

pub fn record_dir(output_dir: &Path) -> PathBuf {
    output_dir.join(".DepotDownloader")
}

pub fn installed_pointer_path(output_dir: &Path, depot_id: u32) -> PathBuf {
    record_dir(output_dir).join(format!("installed-{depot_id}.json"))
}

pub fn stored_manifest_path(output_dir: &Path, depot_id: u32, gid: u64) -> PathBuf {
    record_dir(output_dir).join(format!("manifest-{depot_id}-{gid}.json"))
}

fn write_atomic(path: &Path, text: &str) -> Result<(), Error> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| Error::Io(format!("crear {}: {e}", parent.display())))?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text)
        .map_err(|e| Error::Io(format!("escribir {}: {e}", tmp.display())))?;
    std::fs::rename(&tmp, path)
        .map_err(|e| Error::Io(format!("renombrar a {}: {e}", path.display())))?;
    Ok(())
}

pub fn load_installed_record(output_dir: &Path, depot_id: u32) -> Option<InstalledRecord> {
    let text = std::fs::read_to_string(installed_pointer_path(output_dir, depot_id)).ok()?;
    serde_json::from_str(&text).ok()
}

/// Manifest instalado según el puntero, si existe y parsea. Un registro
/// corrupto o de otro depot se ignora (el motor cae a verificar en disco
/// sin borrado de obsoletos, nunca a reusar a ciegas).
pub fn load_installed_manifest(output_dir: &Path, depot_id: u32) -> Option<Manifest> {
    let record = load_installed_record(output_dir, depot_id)?;
    if record.depot_id != depot_id {
        return None;
    }
    let text =
        std::fs::read_to_string(stored_manifest_path(output_dir, depot_id, record.gid)).ok()?;
    let stored: StoredManifest = serde_json::from_str(&text).ok()?;
    if stored.manifest.depot_id != depot_id || stored.manifest.filenames_encrypted {
        return None;
    }
    Some(stored.manifest)
}

/// Carga un manifest anterior desde archivo: nuestro JSON (con o sin
/// envoltorio `schema`) o un `.manifest` v4/v5 (con zip de CDN o pelado).
/// Para `-previous-manifest`: reparar instalaciones y tests.
pub fn load_previous_manifest_file(path: &Path) -> Result<Manifest, Error> {
    let data =
        std::fs::read(path).map_err(|e| Error::Io(format!("leer {}: {e}", path.display())))?;
    if let Ok(text) = std::str::from_utf8(&data) {
        let trimmed = text.trim_start();
        if trimmed.starts_with('{') {
            if let Ok(stored) = serde_json::from_str::<StoredManifest>(text) {
                return Ok(stored.manifest);
            }
            if let Ok(manifest) = serde_json::from_str::<Manifest>(text) {
                return Ok(manifest);
            }
            return Err(Error::Manifest(format!(
                "{} parece JSON pero no es un manifest guardado valido",
                path.display()
            )));
        }
    }
    let raw = unwrap_manifest_container(&data)?;
    parse_manifest(&raw)
}

/// Registra el manifest recién instalado. Solo tras éxito completo.
/// Retención: quedan el gid nuevo y el anterior; manifests/state de gids
/// más viejos del mismo depot se borran.
pub fn record_installed(
    output_dir: &Path,
    manifest: &Manifest,
    app_id: u32,
    branch: &str,
) -> Result<InstalledRecord, Error> {
    let depot_id = manifest.depot_id;
    let previous_gid = load_installed_record(output_dir, depot_id).map(|r| r.gid);
    let stored = StoredManifest {
        schema: 1,
        manifest: manifest.clone(),
    };
    let text = serde_json::to_string(&stored)
        .map_err(|e| Error::Io(format!("serializar manifest instalado: {e}")))?;
    write_atomic(
        &stored_manifest_path(output_dir, depot_id, manifest.gid),
        &text,
    )?;
    let finished_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let record = InstalledRecord {
        schema: 1,
        depot_id,
        gid: manifest.gid,
        branch: branch.to_string(),
        app_id,
        finished_at,
    };
    let text = serde_json::to_string(&record)
        .map_err(|e| Error::Io(format!("serializar puntero installed: {e}")))?;
    // El puntero va último: es lo que hace visible al gid nuevo.
    write_atomic(&installed_pointer_path(output_dir, depot_id), &text)?;

    // Retención acotada: gid nuevo + anterior.
    let keep: Vec<u64> = [Some(manifest.gid), previous_gid]
        .into_iter()
        .flatten()
        .collect();
    if let Ok(entries) = std::fs::read_dir(record_dir(output_dir)) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            for prefix in [
                format!("manifest-{depot_id}-"),
                format!("state-{depot_id}-"),
            ] {
                if let Some(rest) = name.strip_prefix(&prefix) {
                    if let Some(gid_str) = rest.strip_suffix(".json") {
                        if let Ok(gid) = gid_str.parse::<u64>() {
                            if !keep.contains(&gid) {
                                let _ = std::fs::remove_file(entry.path());
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(record)
}
