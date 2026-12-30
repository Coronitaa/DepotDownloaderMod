# DepotDownloaderMod en Rust (`feat/rust-rewrite`)

Reescritura del motor de depots en Rust: librería embebible con FFI C
(`include/depotdownloader_mod.h`) y binario CLI compatible con los flags
que BlueStar ya usa. El objetivo es el que motivó la reescritura:
estabilidad, bajo consumo y **proceso siempre liberado** (sin sesiones
persistentes ni huérfanos: el motor es una función bloqueante cancelable,
o un proceso hijo de vida acotada que el padre puede matar).

## Licencia y procedencia (cleanroom)

- **El código nuevo de `rust/` es GPL-3.0-or-later** (ver `rust/LICENSE`).
- Es una **reescritura en otro lenguaje, inspirada en el comportamiento
  observable** de DepotDownloader/DepotDownloaderMod: flags del CLI,
  formato `.manifest`, formato de chunks del CDN y contrato que los
  consumidores (BlueStar) esperan. No es una traducción línea por línea
  del código existente.
- **El código .NET histórico del repositorio no se relicencia**: conserva
  su licencia y avisos originales tal como están en la raíz del repo.
  Esta rama agrega código nuevo al lado; no modifica el código viejo.
- Dependencias: solo licencias compatibles con GPL-3.0-or-later
  (MIT / Apache-2.0 / BSD-3-Clause). **Nada GPL-2.0-only linkeado.**
  La auditoría del árbol transitivo se genera con `cargo metadata` y se
  revisa antes de cada release (ver sección Dependencias).

Esto es la posición de licencias del proyecto, no asesoría legal.

## Diseño

- **Sin runtime async**: pool fijo de threads (`-max-downloads`, default
  8, tope 32) con cola acotada (backpressure: el productor bloquea si los
  workers van atrás). Buffers por chunk acotados con tope duro
  (32 MiB); la memoria no crece con el tamaño del depot, solo con la
  metadata del manifest.
- **Cancelación cooperativa** por token (API Rust/FFI), Ctrl+C o línea
  `cancel` por stdin (CLI). Se chequea entre chunks y reintentos.
- **Resume**: state JSON en `<destino>/.DepotDownloader/state-<depot>-<gid>.json`,
  escrito atómicamente tras cada chunk verificado. Cancelar y reanudar
  no re-descarga chunks buenos. `-validate` re-verifica por SHA-1.
- **Dedup** de chunks por SHA entre archivos del mismo manifest.
- **Progreso** por callback (Rust/FFI) o JSON lines (`--json-progress`),
  con throttle de 100 ms en el CLI.
- **Secretos nunca por argv**: depot key desde archivo `-depotkeys`
  (`depotId;hexKey` por línea) o entorno `DDM_DEPOT_KEY`; `-password`
  por argv se rechaza. TLS con rustls (ureq), sin OpenSSL del sistema.
- **Crypto de crates auditados** (RustCrypto: aes/cbc/ecb, sha1), nunca
  implementación propia. Chunks: AES-256 IV-ECB + CBC/PKCS7, contenedores
  `VSZa` (zstd), `VZa` (LZMA) y zip; checksum Adler-32 semilla cero y
  SHA-1 de archivo como en el formato.

## Estado: qué anda y qué no (honesto)

Implementado y testeado (fixture local + Spacewar en vivo por CM
anónimo, sin credenciales):

- Parser `.manifest` (secciones + protobuf wire propio, sin dependencia
  de protobuf), filenames cifrados, tamaños exactos.
- Descarga de chunks desde un CDN base (`DDM_CDN_BASE` o `-use-lancache`)
  con `-manifestfile` + `-depotkeys`, concurrencia acotada, resume,
  cancelación, dedup, validación SHA-1, symlinks/directorios/ejecutables,
  rutas inseguras rechazadas.
- CLI compatible en flags (incluye el prefijo `--depotdownloader` del
  host de BlueStar) y FFI C con token de cancelación y callback JSON.
- **Sesión CM anónima** (feature `cm`, default ON): sin `-manifestfile`,
  el motor resuelve app/depot/branch por PICS, depot key, manifest
  request code y servidores CDN vía `aurelia-steam-vent` +
  `aurelia-steam-cdn` (GPL-3.0-or-later) detrás del adaptador propio
  `src/cm.rs` (ningún tipo de aurelia escapa del módulo; los chunks los
  baja este motor, con rotación de bases CDN entre reintentos).
  Timeout corto + retry rotando CM (aurelia no reintenta) y transporte
  WebSocket propio vía proxy HTTP CONNECT cuando el entorno lo exige
  (el transporte por defecto de aurelia ignora `https_proxy`).
  `--no-default-features` deja el motor liviano sin CM.

**Todavía no** (error honesto, exit 4, nunca éxito falso):

- Login con cuenta/QR/2FA, branch protegida con password y Workshop
  (`-pubfile`/`-ugc`): error honesto exit 4. La sesión CM disponible
  es anónima (apps/depots públicos); apps que exigen cuenta o token
  CDN de cuenta fallan con error explícito.
  `steamroom` (MIT OR Apache-2.0) quedó descartado como capa CM por
  procedencia cleanroom floja, alcance duplicado y sin linux-arm64
  en CI. Nada GPL-2.0-only en ningún caso.
- Integración Blood↔Rust verificada como sidecar acotado (slice 9b):
  BlueStar Blood supervisa este binario con progreso JSON-lines,
  cancel por stdin → gracia → kill de grupo, timeout duro y EOF de
  stdin cancela en modo `DDM_SIDECAR=1` (padre muerto ≠ huérfano);
  fixture 16 MiB en 0,63 s, RSS pico 32,7 MiB, e2e 22/22. FFI es el
  paso posterior una vez verificado `std/ffi` de Blood por target.
- Manifest v4 binario.
- Delta contra manifest anterior (hoy: resume por state + validate).

## Uso

```bash
cargo build --release --manifest-path rust/Cargo.toml
# CM anónimo (sin manifest local ni claves): depot público
./target/release/DepotDownloaderMod -app 480 -depot 481 -dir ./spacewar --json-progress
# Manifest + key del usuario contra un CDN base (fixture/LanCache)
DDM_CDN_BASE=http://127.0.0.1:8080 ./target/release/DepotDownloaderMod \
  -app 730 -depot 731 -manifestfile 731_123.manifest \
  -depotkeys keys.txt -dir ./cs2 --json-progress
```

Como librería: ver `include/depotdownloader_mod.h` (FFI) o la API Rust
(`depotdownloader_mod::{download, DownloadRequest, CancelToken}`).

## Dependencias directas

| Crate | Uso | Licencia |
|---|---|---|
| aes, cbc, ecb | AES-256 de chunks/filenames (RustCrypto) | MIT OR Apache-2.0 |
| sha1 | SHA-1 de archivos | MIT OR Apache-2.0 |
| ruzstd | contenedor VSZa (Rust puro, sin C: cross-compile simple) | MIT |
| flate2 (rust_backend) | deflate de chunks zip | MIT OR Apache-2.0 |
| lzma-rs | contenedor VZa | MIT |
| ureq (rustls) | HTTP/HTTPS de chunks | MIT OR Apache-2.0 |
| serde, serde_json | state de resume / JSON FFI | MIT OR Apache-2.0 |
| ctrlc | Ctrl+C -> cancelación | MIT OR Apache-2.0 |
| aurelia-steam-vent, aurelia-steam-cdn (feature `cm`) | sesión CM anónima, PICS, keys, request codes, CDN | GPL-3.0-or-later |
| tokio, reqwest, tokio-tungstenite/rustls (feature `cm`) | runtime/transporte de la capa CM | MIT / MIT OR Apache-2.0 |

El árbol transitivo completo se audita con `cargo metadata` antes de
publicar; cualquier crate GPL-2.0-only que aparezca bloquea el release.
