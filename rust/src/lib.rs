//! DepotDownloaderMod en Rust: reescritura cleanroom, GPL-3.0-or-later.
//!
//! Libreria embebible (API Rust + FFI C en `include/depotdownloader_mod.h`)
//! y binario CLI compatible con los flags que BlueStar usa hoy.
//!
//! Procedencia: codigo nuevo escrito desde el contrato observable
//! (flags del CLI, formato `.manifest`, formato de chunks del CDN y
//! comportamiento esperado por los consumidores), no una traduccion del
//! codigo .NET historico del repositorio, que conserva su licencia y
//! avisos originales. Ver `rust/README.md`.

pub mod auth;
pub mod chunk;
pub mod cli;
#[cfg(feature = "cm")]
pub mod cm;
pub mod delta;
pub mod engine;
pub mod ffi;
pub mod manifest;
pub mod workshop;

pub use delta::{diff_manifests, ManifestDiff};
pub use engine::{
    download, CancelToken, DownloadReport, DownloadRequest, ProgressEvent, DEFAULT_MAX_CONCURRENT,
};
pub use manifest::Manifest;

use std::fmt;

#[derive(Clone, Debug)]
pub enum Error {
    Config(String),
    Manifest(String),
    Chunk(String),
    Network(String),
    Io(String),
    /// Fallo de autenticación con cuenta (credenciales, Steam Guard,
    /// rate limit, captcha, token rechazado). El CLI sale con código 5.
    Auth(String),
    Cancelled,
    /// Camino todavia no implementado en esta version (p. ej. sesion CM de
    /// Steam). Nunca se finge exito: el CLI sale con codigo 4.
    NotImplemented(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Config(m) => write!(f, "configuracion: {m}"),
            Error::Manifest(m) => write!(f, "manifest: {m}"),
            Error::Chunk(m) => write!(f, "chunk: {m}"),
            Error::Network(m) => write!(f, "red: {m}"),
            Error::Io(m) => write!(f, "io: {m}"),
            Error::Auth(m) => write!(f, "autenticación: {m}"),
            Error::Cancelled => write!(f, "cancelado"),
            Error::NotImplemented(m) => write!(f, "no implementado todavia: {m}"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
