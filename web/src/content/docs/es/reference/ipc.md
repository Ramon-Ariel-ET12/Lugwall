---
title: IPC
description: Métodos y eventos JSON-RPC 2.0 servidos por el demonio en un socket Unix.
---

Solo los comandos que necesitan el demonio en ejecución se sirven por IPC. La
generación de paletas, la exportación JSON, el renderizado de plantillas y la
lectura de configuración son trabajo local de la CLI y no tienen método RPC.

Ruta del socket: `$XDG_RUNTIME_DIR/lugwall/lugwall.sock`, modo `0600`. Sin un
`XDG_RUNTIME_DIR` absoluto cae a `$HOME/.cache/lugwall/lugwall.sock` y después
a `/run/user/<uid>/lugwall/lugwall.sock` (nunca una ruta `/tmp` escribible por
todos). Un archivo de socket obsoleto solo se reemplaza cuando pertenece al
usuario actual y ningún demonio vivo responde a `ping`; las rutas que no son
sockets y los enlaces simbólicos se rechazan. Las conexiones de otro UID se
rechazan con `SO_PEERCRED`.

:::note
El acceso se controla con el modo `0600` del socket y una comprobación de par
con el mismo UID. El transporte es UTF-8, **un objeto JSON por línea**, en ambas
direcciones, con límite de 1 MiB por petición y 16 MiB por respuesta. El demonio
limita las conexiones concurrentes (`64`), los suscriptores de eventos (`32`) y
las colas de suscripción (`256` eventos); las escrituras tienen tiempo límite,
así que un cliente que deja de leer no retiene un hilo indefinidamente, y los
suscriptores desconectados se liberan sin esperar un anuncio.
:::

- Petición: `{"jsonrpc":"2.0","id":1,"method":"status","params":{}}`
  (`params` puede omitirse; `id` se devuelve).
- Respuesta: `{"jsonrpc":"2.0","id":1,"result":{…}}` o
  `{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"…",
  "data":{"stage":"palette"}}}`.
- Notificación (servidor→cliente): `{"jsonrpc":"2.0","method":"palette.changed",
  "params":{…}}`. Los eventos de cadena llevan un `seq` monotónico;
  `engine.status_changed` no.

Códigos de error: `-32700` parseo, `-32601` método desconocido, `-32602` parámetros
inválidos, `-32000` fallo del motor (`data.stage` es `wallpaper` o `theme`; un
fallo de la etapa de color se informa con el evento `pipeline.failed` con
`stage:"color"`).

## Métodos

| Método | Parámetros | Resultado |
|---|---|---|
| `wallpaper.set` | `{path, monitor?, workspace?="1", wallpaper_only?, only_if_missing?}` | `{applied:[{monitor,workspace}], skipped?:[{monitor,workspace,reason}], palette: bool, theme: bool, wallpaper_only: bool, degraded: bool, seq}` |
| `wallpaper.set_batch` | `{monitor, assignments:[{workspace,path}], wallpaper_only?, only_if_missing?}` | `{monitor, applied:[{monitor,workspace,path}], skipped:[{monitor,workspace,reason}], rendered:[{monitor,workspace}], palette: bool, theme: bool, wallpaper_only: bool, degraded: bool, seq}` |
| `wallpaper.get` | `{monitor?, workspace?}` | `{entries:[{monitor,workspace,path}]}` |
| `wallpaper.list` | — | `{monitors:[{name,workspaces:{ws:path}}], known_monitors:[…]}` |
| `wallpaper.transition` | `{name?, easing?, duration_ms?}` | `{transition, easing, duration_ms, supported_transitions, supported_easings, defaults}`; nombres/curvas desconocidos, tipos incorrectos o duración fuera de `50..=2000` son `-32602`. Los cambios se aplican de forma atómica y se persisten en `config.toml` (conservando comentarios y claves no relacionadas). |
| `wallpaper.preview` | `{monitor?, path}` | `{ok}` (no se persiste) |
| `wallpaper.preview_clear` | `{monitor?}` | `{ok}` (restaura la asignación) |
| `theme.get` | — | `{variant, override, variant_mode}` |
| `theme.set` | `{variant: "dark"\|"light"\|"auto"}` | `{variant, applied, resolved, override}` |
| `status` | — | `{version, state, uptime_s, degraded, animated_supported, player, animation{…}, engines{…}, graphics{…}, runtime{…}, last_pipeline{…}}` |
| `cache.info` | — | `{palette{entries,bytes}, posters{…}, palette_json{path,bytes}, state_bytes}` |
| `cache.clear` | `{scope: "palette"\|"posters"\|"all"}` | `{removed}` |
| `daemon.reload` | — | `{ok}` |
| `daemon.quit` | — | `{ok}` (responde primero y después se apaga) |
| `events.subscribe` | `{events?:[…]}` (vacío = todos) | `{subscribed:true}`, después notificaciones |
| `ping` | — | `{pong:true}` |

`status.graphics` informa el backend de renderizado seleccionado sin cambiar
ningún campo existente:

```json
{
  "requested": "auto",
  "selected": "gpu",
  "api": "vulkan",
  "device": "AMD Radeon Graphics (RADV RENOIR)",
  "device_type": "integrated_gpu",
  "vendor_id": 4098,
  "device_id": 5688,
  "driver_version": "26.3.2",
  "presentation": "dmabuf (explicit sync)",
  "dmabuf": true,
  "explicit_sync": true,
  "capabilities": {
    "scaling": true, "transitions": true, "blur": true,
    "dmabuf_export": true, "explicit_sync": true
  },
  "fallback_reason": null
}
```

`selected` es `cpu` o `gpu`; `presentation` identifica la ruta del fotograma
(`dmabuf (explicit sync)`, `dmabuf (implicit sync)`, `wl_shm`,
`wl_shm (gpu readback)`, `headless` o `headless (gpu readback)`).
`fallback_reason` explica un respaldo de inicialización de `gpu` explícito, un error GPU en ejecución que volvió a CPU u otra condición de respaldo del backend.
Con selección CPU los campos existen con `api`/`device` a `null` y las
capacidades en `false`. `daemon.reload` no cambia el renderizador; reinicia el
demonio para aplicar un `graphics.backend` modificado.

`status.animation` (y la respuesta de `wallpaper.transition`) expone el
`transition`, `easing` y `duration_ms` efectivos, además de las listas soportadas
y los valores por defecto; Quickshell y otros clientes leen estos valores en
lugar de mantener una segunda copia. `status.runtime` es diagnóstico aditivo del
motor de transiciones concurrente:

```json
{
  "counters": {
    "started_transitions": 12,
    "completed_transitions": 12,
    "discarded_transitions": 0,
    "failed_transitions": 0,
    "released_transitions": 12,
    "prepared_requests": 12,
    "failed_requests": 0,
    "stale_events": 0,
    "unmapped_events": 0,
    "overload_events": 0,
    "max_concurrent_transitions": 10,
    "max_pending_requests": 4,
    "composited_frames": 84,
    "occluded_frames": 42,
    "presented_frames": 84,
    "backpressure_retries": 0,
    "gpu_fallbacks": 0
  },
  "prep_in_flight": 0,
  "outputs": {
    "HDMI-A-1": {
      "output_id": "HDMI-A-1",
      "active_transitions": [
        {
          "sequence_id": 14,
          "output_id": "HDMI-A-1",
          "source_workspace": "4",
          "destination_workspace": "3",
          "source_workspace_id": 4,
          "destination_workspace_id": 3,
          "source_wallpaper": "/home/u/walls/ws4.jpg",
          "destination_wallpaper": "/home/u/walls/ws3.jpg",
          "received_at_ms": 120340,
          "prep_started_at_ms": 120341,
          "prep_finished_at_ms": 120344,
          "prep_duration_ms": 2.8,
          "admitted_at_ms": 120345,
          "started_at_ms": 120345,
          "admission_to_first_submit_ms": 0.0,
          "first_submit_to_present_ms": 0.0,
          "event_to_first_visible_ms": 5.0,
          "visible_duration_ms": 90.0,
          "duration_ms": 200,
          "current_progress": 0.45,
          "lifecycle_state": "running",
          "effect": "slide",
          "easing": "linear",
          "direction": "backward",
          "rendered_frames": 6,
          "composited_frames": 6,
          "occluded_frames": 0,
          "presented_frames": 6,
          "terminal_frame_rendered": false,
          "last_frame_at_ms": 120434,
          "next_due_ms": 120451,
          "last_frame_interval_ms": 16.7,
          "max_frame_interval_ms": 17.1,
          "request_kind": "workspace"
        }
      ],
      "pending_transitions": 0,
      "last_received_sequence": 15,
      "last_activated_sequence": 14,
      "last_completed_sequence": 13,
      "requested_workspace": "3",
      "presented_workspace": "4",
      "presented_wallpaper": "/home/u/walls/ws4.jpg",
      "presented_sequence": 13,
      "incomplete": false,
      "frame_callback_ready": true,
      "presentation_backpressure": false,
      "playing_path": null,
      "playback_paths": [],
      "playback_sessions": [
        {
          "path": "/home/u/walls/clip.mp4",
          "started": true,
          "decoder_running": true,
          "frames_decoded": 30,
          "frames_presented": 13,
          "frames_dropped": 0,
          "pending_frames": 0,
          "pending_bytes": 0,
          "last_frame_pts_us": 1208334,
          "origin_ms": 14690,
          "next_due_ms": 0,
          "error": null
        }
      ],
      "active_decoder_sessions": 1,
      "live_frame_paths": [],
      "live_frame_bytes": 0,
      "live_shm_pool_bytes": 24883200,
      "retired_shm_pool_bytes": 0,
      "graveyard_shm_pool_bytes": 0,
      "live_gpu_pool_bytes": 0,
      "retired_gpu_pool_bytes": 0,
      "graveyard_gpu_pool_bytes": 0,
      "frame_callbacks_outstanding": 0,
      "callback_timed_out": false,
      "playback_frames_decoded": 30,
      "playback_frames_presented": 13,
      "playback_frames_dropped": 0,
      "playback_pending_frames": 0,
      "playback_pending_bytes": 0,
      "playback_errors": [],
      "active_peak": 5,
      "active_render_targets": 2,
      "active_frame_bytes": 0,
      "pending_prepared_bytes": 0,
      "pending_prep_reserved_bytes": 0
    }
  }
}
```

Las salidas exponen contadores de secuencia, recuentos activos/pendientes,
espacio/fondo/secuencia presentados, disponibilidad de llamadas de fotograma,
contrapresión de presentación, ruta en reproducción, `playback_paths` nativos
activos, `playback_sessions` por ruta (estado del decodificador, fotogramas/bytes
pendientes, último PTS, origen/próximo vencimiento y error preservado),
`active_decoder_sessions`, `live_frame_paths`/`live_frame_bytes` (fotogramas
animados propiedad del motor), bytes de grupos Wayland (`live_shm_pool_bytes`,
`retired_shm_pool_bytes`, `graveyard_shm_pool_bytes`, `live_gpu_pool_bytes`,
`retired_gpu_pool_bytes`, `graveyard_gpu_pool_bytes`), más
`frame_callbacks_outstanding`/`callback_timed_out`, contadores
`playback_frames_decoded/presented/dropped`, `playback_errors`, recuentos y bytes
pendientes de reproducción, pico de concurrencia, objetivos de render activos y
presupuestos de bytes activos/pendientes. `status.player` es `"native"` cuando el
decodificador FFmpeg integrado está disponible; no se lanza ningún reproductor
externo. Cada transición activa expone su identidad inmutable (secuencia,
salida, espacio y rutas de origen/destino), inicio/admisión (el reloj visible no
se inicia hasta que el backend acepta el primer fotograma de progreso 0),
duración, progreso, estado de ciclo de vida (`created`, `running`, `completed`,
`discarded`, `released` o `failed` excepcional), efecto/suavizado/dirección, conteos de
fotogramas renderizados/compuestos/ocluidos/presentados, estado del fotograma
terminal, próxima fecha, intervalos y tiempos (`prep_duration_ms`,
`event_to_first_visible_ms`, `admission_to_first_submit_ms`,
`first_submit_to_present_ms`, `visible_duration_ms`). Las transiciones ocluidas
renderizan sus propios fotogramas sin presentarlos.
`started_transitions` es igual a la suma de `completed_transitions`,
`discarded_transitions` y `failed_transitions` cuando todo el trabajo se asienta;
`released_transitions` es igual a ese total terminal. Los cambios de espacio
nunca cancelan transiciones ya iniciadas; por defecto se ejecutan hasta 10
transiciones activas globalmente y superar el límite descarta de inmediato la
transición activa más antigua para que empiece la nueva. Las transiciones
descartadas liberan sus recursos sin contar como completadas ni fallidas.

Los eventos de espacio reciben identificadores de secuencia monótonos de forma
atómica al enviarse y se admiten en ese orden por salida aunque la preparación
termine en otro orden. Una ráfaga `4 → 3 → 4` ejecuta transiciones concurrentes
bajo la guarda de concurrencia y termina con el fondo del espacio 4;
`wallpaper.changed`/`palette.changed` se publican para el destino confirmado más
reciente del monitor enfocado, nunca para una finalización antigua tardía ni para
sobrescrituras de un monitor no enfocado.

`wallpaper.set` con `wallpaper_only` pinta y asigna sin generar una paleta ni
renderizar plantillas, y no publica `palette.changed` / `theme.changed`. Con
`only_if_missing` no hace nada para un espacio que ya tiene asignación (y lo dice
en `skipped`).

`wallpaper.set_batch` asigna un conjunto completo de espacios para un solo
monitor: `monitor` es obligatorio y debe ser un nombre de salida válido;
`assignments` es un arreglo no vacío de hasta 64 espacios únicos con archivos
existentes. Todo el lote se valida antes de cambiar nada; una ruta ausente o
inválida, un nombre de monitor inválido, un espacio vacío o solo con espacios,
de más de 64 caracteres o con caracteres de control, o un espacio duplicado
rechaza la solicitud con `-32602` y deja las asignaciones intactas. Cuando no está
degradado, un nombre de monitor bien formado que el compositor no informa falla
con `-32000` (`data.stage` es `wallpaper`) tras la validación. En modo degradado
no hay espacio activo que pintar; las entradas se persisten igualmente. Las
entradas válidas se persisten para el monitor con una única escritura atómica del
archivo de asignaciones. Solo se pinta el espacio que el compositor informa como activo en
esa salida (como máximo una vez, con la transición configurada) y aparece en
`rendered`; los espacios inactivos se guardan sin renderizar. Un lote con
`wallpaper_only:false` ejecuta la cadena de paleta/plantillas como máximo una vez,
para ese espacio activo. `only_if_missing` omite los espacios que ya tienen
asignación y los informa en `skipped`. Los demás monitores nunca se modifican.
Todas las entradas aplicadas/omitidas comparten una secuencia de eventos y un
`wallpaper.changed` por espacio; `palette.changed`/`theme.changed` solo siguen
cuando el espacio activo ejecutó la cadena de color.

## Eventos

| Evento | Parámetros |
|---|---|
| `wallpaper.changed` | `{monitor,workspace,path,seq}` |
| `palette.changed` | `{mode,from_cache,seq}` |
| `theme.changed` | `{variant,partial,seq}` |
| `engine.status_changed` | `{engine,status}` |
| `pipeline.failed` | `{stage,detail,seq}` |

`wallpaper.changed` también lleva un motivo en `skipped` cuando una petición con
`only_if_missing` dejó ese espacio sin cambios, incluidos los espacios omitidos de
un lote.

Una cadena completa emite `wallpaper.changed`, después `palette.changed` y
después `theme.changed` (`partial:true` cuando falla una plantilla).
`engine.status_changed` informa transiciones reales: `{daemon, ready}` después de
la paleta y el pintado iniciales (con un límite de 10 s), `{daemon, reloaded}`
después de una recarga correcta,
`{daemon, stopping}` una vez antes de salir, y `{wallpaper, ready|degraded}`
cuando cambia la disponibilidad del compositor.

## Ejemplo

```bash
printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"status","params":{}}' \
  | socat - "UNIX-CONNECT:$XDG_RUNTIME_DIR/lugwall/lugwall.sock"
```
