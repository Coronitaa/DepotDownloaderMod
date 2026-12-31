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
 * Con manifest_file, branch_password se rechaza (codigo 4): sin
 * resolucion CM no hay donde usarla.
 *
 * 2) Resolucion CM anonima (sin manifest_file, con app_id; requiere
 *    la feature cm, default ON; sin ella devuelve 4):
 * {
 *   "app_id": 480,                             // requerido
 *   "depot_id": 481,                           // opcional: CM elige
 *   "branch": "public",                        // opcional, default public
 *   "manifest_id": 123456789,                  // opcional: gid puntual
 *   "output_dir": "ruta/destino",              // requerido
 *   "max_concurrent": 8,                       // opcional
 *   "validate": false,                         // opcional
 *   "delta": true, "delete_obsolete": true,    // opcionales
 *   "record_installed": true,                  // opcional
 *   "previous_manifest_file": "ruta/previo",   // opcional
 *   "branch_password": "...",                  // opcional, solo en proceso
 *   "depot_key_hex": "...",                    // opcional: override de la
 *                                              // key que resuelva CM
 *   "cdn_base": "https://host-cdn"             // opcional: unica base en
 *                                              // vez de las descubiertas
 * }
 * Solo anonimo: username/password de cuenta y Workshop (pubfile/ugc)
 * no estan expuestos por FFI y devuelven 4 sin tocar la red.
 * branch_password y depot_key_hex viajan dentro del JSON en memoria
 * del proceso anfitrion (nunca argv) y no se loguean ni van en
 * errores ni eventos.
 *
 * Eventos JSON del callback: en el camino CM primero
 * {"event":"resolved","app_id":N,"depot_id":N,"branch":"...",
 *  "gid":N,"cdn_bases":N} (cantidad efectiva de bases; 1 con override
 * cdn_base; sin secretos), despues started / progress /
 * delta_reuse / file_completed / done en ambos caminos.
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

/* Ejecuta la descarga. Devuelve 0 ok, 1 error, 2 config, 3 cancelado,
 * 4 no implementado (p. ej. camino CM sin feature cm, cuenta/Workshop
 * por FFI, branch_password con manifest_file), 5 fallo de
 * autenticacion. token puede ser NULL. */
int ddm_download_json(const char *request_json, void *token,
                      ddm_progress_callback callback, void *user_data);

/* Ultimo error del hilo actual. Vale hasta la proxima llamada FFI en el
 * mismo hilo. No liberar. */
const char *ddm_last_error(void);

#ifdef __cplusplus
}
#endif

#endif /* DEPOTDOWNLOADER_MOD_H */
