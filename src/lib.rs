//! Sompitra : petit moteur de stockage objet compatible S3. Un seau, une clé, des fichiers rendus intacts.

pub mod config;
pub mod journal;
pub mod report;
pub mod seats;
pub mod server;
pub mod sigv4;
pub mod store;

/// Octets en hexadécimal minuscule.
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}
