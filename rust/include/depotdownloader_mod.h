/* DepotDownloaderMod (Rust) - FFI C embebible.
 *
 * Codigo nuevo GPL-3.0-or-later. Ver rust/README.md para procedencia,
 * diseno y estado (que caminos estan implementados y cuales no).
 *
 * Request JSON para ddm_download_json:
 * {
 *   "app_id": 730,
 *   "depot_id": 731,
 *   "manifest_file": "ruta/al/731_123.manifest",
 *   "depot_keys_file": "ruta/depotkeys.txt",   // o "depot_key_hex": "..."
 *   "output_dir": "ruta/destino",
 *   "cdn_base": "https://host-cdn",            // chunk: {cdn}/depot/{id}/chunk/{sha}
 *   "max_concurrent": 8,
 *   "validate": false
 * }
 *
 * Eventos JSON del callback: started / progress / file_completed / done.
 * La descarga es bloqueante y cancelable con el token; el state de resume
 * queda en <output_dir>/.DepotDownloader/ tras cada chunk verificado.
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
 * 4 no implementado todavia. token puede ser NULL. */
int ddm_download_json(const char *request_json, void *token,
                      ddm_progress_callback callback, void *user_data);

/* Ultimo error del hilo actual. Vale hasta la proxima llamada FFI en el
 * mismo hilo. No liberar. */
const char *ddm_last_error(void);

#ifdef __cplusplus
}
#endif

#endif /* DEPOTDOWNLOADER_MOD_H */
