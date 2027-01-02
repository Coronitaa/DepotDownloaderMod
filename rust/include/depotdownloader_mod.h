/* DepotDownloaderMod (Rust) - FFI C embebible.
 *
 * Codigo nuevo GPL-3.0-or-later. Ver rust/README.md para procedencia,
 * diseno y estado (que caminos estan implementados y cuales no).
 *
 * ddm_download_json acepta dos formas de request JSON. Un campo
 * opcional en null equivale a omitirlo.
 *
 * 1) Manifest local (historico): manifest_file + cdn_base obligatorios.
 * {
 *   "app_id": 730,                             // opcional, informativo
 *   "depot_id": 731,                           // opcional
 *   "manifest_file": "ruta/al/731_123.manifest",
 *   "depot_keys_file": "ruta/depotkeys.txt",   // o "depot_key_hex": "..."
 *   "output_dir": "ruta/destino",
 *   "cdn_base": "https://host-cdn",            // chunk: {cdn}/depot/{id}/chunk/{sha}
 *   "max_concurrent": 8,                       // opcional
 *   "validate": false,                         // opcional
 *   "delta": true, "delete_obsolete": true,    // opcionales
 *   "record_installed": true,                  // opcional
 *   "previous_manifest_file": "ruta/previo"     // opcional
 * }
 * Con manifest_file, branch_password/username/pubfile/ugc se rechazan
 * (codigo 4): sin resolucion CM no hay donde usarlos.
 *
 * 2) Resolucion CM (sin manifest_file; requiere la feature cm,
 *    default ON; sin ella devuelve 4). Depot con app_id, o Workshop
 *    con pubfile/ugc (app_id opcional en pubfile: sale del item;
 *    pubfile tiene precedencia sobre ugc). Con username la sesion es
 *    con cuenta; sin el, anonima:
 * {
 *   "app_id": 480,                             // depot: requerido
 *   "depot_id": 481,                           // opcional: CM elige /
 *                                              // override workshopdepot
 *   "branch": "public",                        // opcional (no Workshop)
 *   "manifest_id": 123456789,                  // opcional (no Workshop)
 *   "pubfile": 123, "ugc": 456,                // Workshop, opcionales
 *   "username": "cuenta",                      // opcional: sesion con
 *                                              // cuenta (ver abajo)
 *   "remember_password": false,                // opcional: persistir
 *                                              // refresh token
 *   "no_mobile": false, "login_id": 42,        // opcionales
 *   "output_dir": "ruta/destino",              // requerido
 *   "max_concurrent": 8,                       // opcional
 *   "validate": false,                         // opcional
 *   "delta": true, "delete_obsolete": true,    // opcionales
 *   "record_installed": true,                  // opcional
 *   "previous_manifest_file": "ruta/previo",   // opcional
 *   "branch_password": "...",                  // opcional, solo en
 *                                              // proceso (compatibilidad)
 *   "depot_key_hex": "...",                    // opcional: override de la
 *                                              // key que resuelva CM
 *   "depot_keys_file": "ruta/depotkeys.txt",   // opcional: claves
 *                                              // provistas por depot/app
 *   "cdn_base": "https://host-cdn"             // opcional: unica base en
 *                                              // vez de las descubiertas
 * }
 * Password de cuenta NUNCA por JSON: un campo "password" se rechaza
 * (codigo 2, sin filtrar el valor). La cuenta entra por sesion
 * guardada (refresh token del almacen; login previo por CLI con
 * -login-only -username <cuenta>), DDM_PASSWORD o DDM_PASSWORD_FILE
 * del proceso anfitrion. El FFI no hace prompts: Steam Guard solo por
 * confirmacion en la app (salvo no_mobile) o DDM_GUARD_CODE. QR
 * ("qr":true, sin username): login escaneando con la app de Steam;
 * emite {"event":"qr_challenge","challenge_url":...,"qr_ascii":...}
 * por el callback en cada rotacion. La challenge_url es secreto
 * efimero: mostrarla, nunca loguearla ni persistirla.
 * branch_password: si falta en el JSON se lee de DDM_BRANCH_PASSWORD
 * o DDM_BRANCH_PASSWORD_FILE del anfitrion, sin prompt. Ningun secreto
 * se loguea ni va en errores ni eventos. En Workshop legacy el archivo
 * queda dentro de output_dir con nombre saneado; el evento resolved
 * legacy trae filename/file_size, nunca la file_url.
 *
 * Eventos JSON del callback: en el camino CM primero
 * {"event":"resolved","app_id":N,"depot_id":N,"branch":"...",
 *  "gid":N,"cdn_bases":N} (cantidad efectiva de bases; 1 con override
 * cdn_base; sin secretos; Workshop legacy: {"event":"resolved",
 * "app_id":N,"workshop_item":N,"legacy":true,"filename":"...",
 * "file_size":N}), despues started / progress / delta_reuse /
 * file_completed / done en ambos caminos.
 * La descarga es bloqueante y cancelable con el token, tambien
 * durante la resolucion CM; el state de resume queda en
 * <output_dir>/.DepotDownloader/ tras cada chunk verificado.
 */
#ifndef DEPOTDOWNLOADER_MOD_H
#define DEPOTDOWNLOADER_MOD_H

#ifdef __cplusplus
extern "C" {
#endif

typedef void (*ddm_progress_callback)(const char *event_json, void *user_data);

/* Version del crate, C string estatico. No liberar. */
const char *ddm_version(void);

/* Token de cancelacion opaco. */
void *ddm_cancel_token_new(void);
void ddm_cancel_token_cancel(void *token);
void ddm_cancel_token_free(void *token);

/* Ejecuta la descarga. Devuelve 0 ok, 1 error, 2 config (incluye
 * password de cuenta por JSON), 3 cancelado, 4 no implementado (p. ej.
 * camino CM sin feature cm, QR, username/pubfile/ugc/branch_password
 * con manifest_file), 5 fallo de autenticacion. token puede ser NULL. */
int ddm_download_json(const char *request_json, void *token,
                      ddm_progress_callback callback, void *user_data);

/* Ultimo error del hilo actual. Vale hasta la proxima llamada FFI en el
 * mismo hilo. No liberar. */
const char *ddm_last_error(void);

#ifdef __cplusplus
}
#endif

#endif /* DEPOTDOWNLOADER_MOD_H */
