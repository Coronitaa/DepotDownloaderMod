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
  (`depotId;hexKey` por línea) o entorno `DDM_DEPOT_KEY`; contraseña de
  cuenta por `DDM_PASSWORD`, `DDM_PASSWORD_FILE` o prompt sin eco (ver
  «Login con cuenta»); password de branch por entorno
  `DDM_BRANCH_PASSWORD`, archivo `DDM_BRANCH_PASSWORD_FILE` o prompt
  sin eco en la terminal de control (en el FFI, dentro del JSON de
  request en proceso por compatibilidad, o entorno/archivo del
  anfitrión; la password de cuenta nunca va por JSON); `-password`,
  `-branchpassword` y `-betapassword` por argv se rechazan sin filtrar
  el valor. `-beta` es alias de `-branch`. TLS con
  rustls (ureq), sin OpenSSL del sistema.
- **Delta entre manifests**: al completar se persiste el manifest
  instalado (`<destino>/.DepotDownloader/manifest-<depot>-<gid>.json` +
  puntero `installed-<depot>.json`, escrito último y solo tras éxito).
  El update siguiente reusa chunks verificados por SHA-1 en disco —
  mismo destino, otro offset/archivo vía staging por chunk cancelable y
  resumible —, no toca archivos sin cambios, borra obsoletos solo del
  manifest anterior tras el éxito (poda directorios vacíos, nunca
  archivos ajenos) y reporta `chunks_reused_delta`/`bytes_saved`/
  `files_removed` en el JSON `done`. Sin registro previo igual verifica
  en destino, sin borrar. `-previous-manifest <file>` (`.manifest`
  v4/v5 o JSON guardado), `-no-delta`, `-no-delete`. La verificación
  delta lee cada chunk reusado una vez (buffer acotado por chunk, tope
  32 MiB); la memoria no crece con el depot.
- **Crypto de crates auditados** (RustCrypto: aes/cbc/ecb, sha1), nunca
  implementación propia. Chunks: AES-256 IV-ECB + CBC/PKCS7, contenedores
  `VSZa` (zstd), `VZa` (LZMA) y zip; checksum Adler-32 semilla cero y
  SHA-1 de archivo como en el formato.

## Estado: qué anda y qué no (honesto)

Implementado y testeado (fixture local + Spacewar/Workshop en vivo por
CM anónimo y rechazo de login inventado, sin credenciales reales):

- Parser `.manifest` v5 (secciones + protobuf wire propio, magic de fin
  real `0x32C415AB` y el viejo de fixtures, secciones desconocidas
  saltadas, metadata completa y `sha_filename`) y **v4 binario Steam3**
  (`0x16349781`, para `-manifestfile` locales viejos; symlink v4 con el
  target como chunk), filenames cifrados, tamaños exactos.
- Descarga de chunks desde un CDN base (`DDM_CDN_BASE` o `-use-lancache`)
  con `-manifestfile` + `-depotkeys`, concurrencia acotada, resume,
  cancelación, dedup, validación SHA-1, symlinks/directorios/ejecutables,
  rutas inseguras rechazadas.
- CLI compatible en flags (incluye el prefijo `--depotdownloader` del
  host de BlueStar) y FFI C con token de cancelación y callback JSON.
  El FFI (`ddm_download_json`, contrato en
  `include/depotdownloader_mod.h`) acepta dos formas de request: con
  `manifest_file` el camino histórico (manifest local + `cdn_base`
  obligatoria; `branch_password`/`username`/`pubfile`/`ugc` rechazados
  con código 4) y sin `manifest_file` la **resolución CM** (feature
  `cm`): depot con `app_id` (`depot_id`/`branch` default
  `public`/`manifest_id` opcionales) o Workshop con `pubfile`/`ugc`
  (`app_id` opcional en `pubfile`, precedencia de `pubfile` sobre
  `ugc`; legacy descarga el archivo a `output_dir`, moderno baja el
  depot de workshop), `output_dir` requerido,
  `max_concurrent`/`validate`/`delta`/`delete_obsolete`/
  `record_installed` como siempre, `depot_key_hex` override y
  `depot_keys_file` de claves provistas (por depot o por app),
  `cdn_base` override como única base en vez de las descubiertas (sin
  token CDN) y `branch_password` opcional en proceso vía JSON
  (compatibilidad; si falta, `DDM_BRANCH_PASSWORD`/
  `DDM_BRANCH_PASSWORD_FILE` del anfitrión, sin prompt). Con
  `username` (+ `remember_password`/`no_mobile`/`login_id`
  opcionales) la sesión es con cuenta: **password de cuenta nunca por
  JSON** (un campo `password` sale código 2 sin filtrar el valor);
  entra por sesión guardada, `DDM_PASSWORD` o `DDM_PASSWORD_FILE` del
  proceso anfitrión, sin prompts (Guard por confirmación en la app o
  `DDM_GUARD_CODE`), igual que el sidecar. Antes de `started` emite
  `{"event":"resolved",...}` sin secretos (depot:
  `app_id`/`depot_id`/`branch`/`gid`/`cdn_bases` efectivo, 1 con
  override; Workshop legacy: `app_id`/`workshop_item`/`legacy`/
  `filename`/`file_size`, nunca la `file_url`); el token cancela
  también durante la resolución. Sin feature `cm` el camino CM sale 4
  honesto. Con `qr:true` (sin `username`) el login es escaneando con
  la app de Steam y emite eventos `qr_challenge` (challenge_url +
  qr_ascii) por el callback. Códigos FFI: 0 ok, 1 error, 2 config, 3
  cancelado, 4 no implementado, 5 autenticación.
- **Sesión CM única, anónima o con cuenta** (feature `cm`, default ON):
  sin `-manifestfile`, el motor entra anónimo o con `-username` (ver
  «Login con cuenta») por una sola costura (`Session` en `src/cm.rs`) y
  sobre esa sesión resuelve depot/branch protegida y Workshop: PICS
  propio (KV crudo + access token: `encryptedmanifests`,
  `pwdrequired`/`privatebranches` y `workshopdepot` del mismo parseo),
  depot key, manifest request code y servidores CDN vía
  `aurelia-steam-vent` + `aurelia-steam-cdn` (GPL-3.0-or-later) detrás
  del adaptador propio (ningún tipo de aurelia ni del proto escapa del
  módulo; los chunks los baja este motor, con rotación de bases CDN
  entre reintentos, y el tramo final `finish_depot` es compartido).
  Timeout corto + retry rotando CM **solo en el transporte, antes de
  mandar credenciales** (aurelia no reintenta; reintentar el login
  dispara rate limit/captcha) y transporte WebSocket propio vía proxy
  HTTP CONNECT cuando el entorno lo exige (el transporte por defecto de
  aurelia ignora `https_proxy`). `--no-default-features` deja el motor
  liviano sin CM (y sin login con cuenta ni Workshop: exit 4 honesto).
- **Login con cuenta** (`-username`, vía C): usuario/contraseña con RSA
  de la librería, Steam Guard por código email/móvil o confirmación en
  la app (salvo `-no-mobile`), machine token (`guard_data`) persistido,
  y re-login con refresh token guardado. La misma sesión sirve para
  depot, branch protegida y Workshop. Detalle abajo.
- **Workshop `-pubfile`/`-ugc`** (feature `cm`, misma sesión): `-pubfile`
  resuelve el item con `PublishedFile.GetDetails#1` (mensajes de
  `aurelia-steam-vent-proto` =0.7.0, MIT, ya transitiva; la lógica pura
  y la descarga legacy viven en `src/workshop.rs`). Si el item trae
  `file_url` es legacy: descarga HTTPS directa atómica a `-dir` con
  nombre saneado, progreso `NN.N%`/JSON y cancelación sin residuales.
  Si no, `hcontent_file` es el manifest gid del depot de workshop
  (`workshopdepot` del PICS propio compartido, fallback app_id) y baja
  por el motor de chunks común, con key de `-depotkeys` (indexada por
  depot o por appId) o pedida por CM. `-ugc` con cuenta pide UGC
  details por CM (`CMsgClientUFSGetUGCDetails`, legacy); en anónimo
  trata el id como manifest gid (paridad con el clásico; verificado en
  vivo que Steam no entrega UGC details a anónimo: la consulta queda
  sin respuesta útil, el legacy va por `-pubfile`). `-app` puede
  omitirse en `-pubfile` (sale del `consumer_appid`); `-pubfile` tiene
  precedencia sobre `-ugc`. Alcance anónimo honesto: legacy + apps
  gratuitas/que permiten anónimo; un item de juego pago falla exit 1
  con `No valid depot key` / `No manifest request code` /
  `Encountered 401` (los substrings que BlueStar clasifica como "se
  necesita cuenta dueña"), nunca exit 0 sin archivos ni exit 4
  genérico, y con `-username` de la cuenta dueña baja por la misma
  sesión. Colecciones no se expanden (error claro, y mandan sobre
  `file_url`/`hcontent_file`, que en una colección pueden ser la
  preview).
- **Branch protegida con password** (feature `cm`): PICS propio
  conservando KV y access token (branches `pwdrequired`,
  `encryptedmanifests` en forma `encrypted_gid_2` y vieja,
  `privatebranches`), `CheckAppBetaPassword` y private beta por
  `job`/`service_method` con `aurelia-steam-vent-proto =0.7.0` directo,
  descifrado del gid AES-256-ECB/PKCS7 con el hash de branch y request
  code con `app_branch`/`branch_password_hash`. Password solo por
  `DDM_BRANCH_PASSWORD`, `DDM_BRANCH_PASSWORD_FILE` o prompt sin eco en
  la terminal de control (mismo mecanismo que la contraseña de cuenta:
  termios en `/dev/tty`, `SetConsoleMode` en `CONIN$`; la rama Windows
  no está verificada en Windows real).
  **Verificado con fixtures/mock, no en vivo**: falta una branch pública
  con password conocida autorizada para confirmar que la sesión anónima
  alcanza y que el plaintext del gid es u64 LE (inferencia fuerte de la
  literatura, codificada en el fixture).

**Todavía no** (error honesto, exit 4, nunca éxito falso):

- Login por **QR**: implementado sin forkear aurelia (que no lo
  expone): begin/poll HTTP propio contra `IAuthenticationService`
  (protobuf, tipos MIT de `aurelia-steam-vent-proto`) y logon CM con
  el refresh token obtenido. `-qr` en CLI (QR en terminal o evento
  `qr_challenge` con `--json-progress`), `-login-only -qr` y
  `qr:true` por FFI. Begin verificado en vivo contra Steam
  (2027-01-01); el escaneo real y el scope del token para logon CM
  quedan para la prueba física. Captcha de login con contraseña no
  se puede responder: el protocolo no trae gid ni campo de respuesta
  (sale exit 5 sugiriendo QR). Branch protegida
  sin password disponible: exit 4 con el mensaje de cómo pasarla;
  password rechazada o que no desbloquea la branch pedida: error de
  configuración (exit 2) listando las branches desbloqueadas, nunca
  caída silenciosa a `public`. En sesión anónima, apps/items que
  exigen cuenta o token CDN de cuenta fallan con error explícito.
  Salidas del CLI: 0 ok, 1 error, 2 uso/config, 3 cancelado, 4 no
  implementado, 5 fallo de autenticación.
  `steamroom` (MIT OR Apache-2.0) quedó descartado como capa CM por
  procedencia cleanroom floja, alcance duplicado y sin linux-arm64
  en CI. Nada GPL-2.0-only en ningún caso.
- Integración Blood↔Rust verificada como sidecar acotado (slice 9b):
  BlueStar Blood supervisa este binario con progreso JSON-lines,
  cancel por stdin → gracia → kill de grupo, timeout duro y EOF de
  stdin cancela en modo `DDM_SIDECAR=1` (padre muerto ≠ huérfano);
  fixture 16 MiB en 0,63 s, RSS pico 32,7 MiB, e2e 22/22. El FFI con
  resolución CM (anónima, con cuenta y Workshop) ya está implementado
  de este lado (ver arriba); enlazarlo desde Blood y verificar
  `std/ffi` por target es el frente siguiente, todavía no verificado
  en vivo desde Blood.
- Interop con instalaciones de DepotDownloader (`depot.config` no se
  lee): el primer update reusa por verificación en disco, sin borrado
  de obsoletos hasta tener manifest anterior propio.
- CRC de metadata y firma del manifest no se validan (igual que
  SteamKit/aurelia).

## Login con cuenta (`-username`)

```bash
# Primera vez: prompt sin eco + Steam Guard; guarda el refresh token
./DepotDownloaderMod -app <id> -depot <id> -username <cuenta> -remember-password -dir ./juego
# Siguientes: re-login con el token guardado, sin contraseña ni Guard
./DepotDownloaderMod -app <id> -depot <id> -username <cuenta> -dir ./juego
# Solo login (sin descargar): verifica y deja la sesión guardada
./DepotDownloaderMod -login-only -username <cuenta>
# Estado local y logout (sin red)
./DepotDownloaderMod -auth-status [-username <cuenta>] [--json-progress]
./DepotDownloaderMod -logout [-username <cuenta>]
```

- **Orden**: refresh token guardado vigente → contraseña. Si Steam
  rechaza el token (revocado/expirado) se borra y se cae a contraseña;
  un fallo de red o rate limit no borra el token ni reintenta login.
- **Contraseña**: `DDM_PASSWORD`, archivo `DDM_PASSWORD_FILE` (se avisa
  si en Unix no es 0600) o prompt sin eco en la terminal de control
  (`/dev/tty` / `CONIN$`, nunca stdin). `-password` por argv se rechaza.
  La contraseña se zeroiza en memoria y nunca se loguea.
- **Steam Guard**: confirmación en la app preferida salvo `-no-mobile`;
  código por `DDM_GUARD_CODE` (un solo uso) o prompt en la terminal,
  tope 3 intentos. Deadline total de login 300 s
  (`DDM_LOGIN_TIMEOUT_SECS`), cancelable con Ctrl+C / `cancel` en stdin.
- **`-remember-password`** persiste el refresh token; sin eso no se
  guarda token (el `guard_data`/machine token sí, para no pedir Guard
  en cada corrida). **`-loginid`** fija el ID de sesión CM; por defecto
  uno estable propio derivado del machine id (distinto de 0, para no
  pisar el cliente Steam del usuario).
- **Almacén de sesión** (`src/auth.rs`): JSON por cuenta con refresh
  token, guard_data y machine id estable. Ruta: `DDM_SESSION_FILE`, o
  `$XDG_DATA_HOME/depotdownloader-mod/session.json` /
  `~/.local/share/depotdownloader-mod/session.json` (Windows:
  `%APPDATA%\DepotDownloaderMod\session.json`). Escritura atómica,
  0600 en Unix (directorio 0700); en Windows queda la ACL del perfil.
  El token va en claro protegido solo por permisos de archivo, igual
  que DepotDownloader. Borrar el archivo = olvidar la cuenta (Steam no
  ofrece revocación por esta vía). Nunca va en argv, logs ni JSON de
  progreso.
- **Login-solo / logout / estado**: `-login-only -username <cuenta>`
  establece la sesión por la misma costura (token guardado o
  contraseña + Guard), la cierra sin descargar y guarda el refresh
  token (implica `-remember-password`; si no se pudo persistir, error).
  No se combina con opciones de descarga (exit 2). `-auth-status`
  muestra el estado local (presencia de refresh token/guard_data y
  steam_id, sin valores y sin red: no valida el token contra Steam) de
  una cuenta o de todas. `-logout` borra la entrada local completa
  (refresh token, guard_data, machine id) de una cuenta o de todas,
  reescribiendo el almacén atómicamente; si no quedan cuentas el
  archivo se sobrescribe con ceros y se borra (borrado lógico: no
  garantiza wipe físico en SSD). No revoca nada del lado de Steam.
  `-logout`/`-auth-status` funcionan también sin feature `cm`;
  `-login-only` sin `cm` sale exit 4. Con `--json-progress` los tres
  emiten un objeto JSON (`login`/`logout`/`auth_status`) sin secretos.
- **Sidecar** (`DDM_SIDECAR=1`): stdin es el canal de cancelación, así
  que no hay prompts. Login solo con token guardado o
  `DDM_PASSWORD`/`DDM_PASSWORD_FILE` (+ `DDM_GUARD_CODE` si Steam pide
  código); si no, error claro (exit 5) pidiendo login previo por CLI.
- **Errores de auth** salen con exit 5 y mensaje en español
  (credenciales, rate limit, captcha, Guard, token rechazado),
  normalizando las dos formas de aurelia (`LoginError` en el logon y
  `ApiError(EResult)` en la fase previa).
- **QR sí** (ver arriba). Access token/licencias tampoco se
  exponen en la librería y no hacen falta para bajar depots.

## Uso

```bash
cargo build --release --manifest-path rust/Cargo.toml
# CM anónimo (sin manifest local ni claves): depot público
./target/release/DepotDownloaderMod -app 480 -depot 481 -dir ./spacewar --json-progress
# Branch protegida: password por entorno, nunca argv
DDM_BRANCH_PASSWORD=... ./target/release/DepotDownloaderMod \
  -app 480 -depot 481 -branch beta -dir ./spacewar --json-progress
# Workshop: item legacy o de app gratuita, anonimo (-app opcional en -pubfile);
# con -username de la cuenta duena, misma sesion para item pago / -ugc legacy
./target/release/DepotDownloaderMod -pubfile 148063940 -dir ./item --json-progress
./target/release/DepotDownloaderMod -app 440 -pubfile 1233587000 -dir ./item
# Manifest + key del usuario contra un CDN base (fixture/LanCache)
DDM_CDN_BASE=http://127.0.0.1:8080 ./target/release/DepotDownloaderMod \
  -app 730 -depot 731 -manifestfile 731_123.manifest \
  -depotkeys keys.txt -dir ./cs2 --json-progress
```

Como librería: ver `include/depotdownloader_mod.h` (FFI) o la API Rust
(`depotdownloader_mod::{download, DownloadRequest, CancelToken}`).
Request FFI CM (Spacewar anónimo; con cuenta se agrega
`"username":"cuenta"` y la password entra por sesión guardada o
entorno/archivo del anfitrión, nunca por JSON; Workshop:
`{"pubfile":123,"output_dir":"./item"}`) y eventos:

```json
{"app_id":480,"depot_id":481,"output_dir":"./spacewar"}
{"event":"resolved","app_id":480,"depot_id":481,"branch":"public","gid":123,"cdn_bases":7}
{"event":"started","total_bytes":0,"total_chunks":0,"skipped_chunks":0}
```

(`gid`/`cdn_bases` de ejemplo; siguen `progress`/`done` como en el
camino con `manifest_file`.)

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
| aurelia-steam-vent, aurelia-steam-cdn (feature `cm`) | sesión CM anónima/con cuenta, PICS, keys, request codes, CDN | GPL-3.0-or-later |
| aurelia-steam-vent-proto =0.7.0 (feature `cm`) | tipos protobuf Steam (beta password, private beta, request code, PublishedFile.GetDetails, UGC details) | MIT |
| keyvalues-parser =0.2.4 (feature `cm`) | KeyValues de appinfo PICS | MIT OR Apache-2.0 |
| libc (solo Unix) | prompt sin eco (termios) | MIT OR Apache-2.0 |
| tokio, reqwest, tokio-tungstenite/rustls (feature `cm`) | runtime/transporte de la capa CM | MIT / MIT OR Apache-2.0 |

El árbol transitivo completo se audita con `cargo metadata` antes de
publicar; cualquier crate GPL-2.0-only que aparezca bloquea el release.
