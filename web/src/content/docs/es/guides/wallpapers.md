---
title: Fondos de pantalla
description: Asigna, pinta y previsualiza fondos por monitor y por espacio de trabajo.
---

El motor de fondos responde una pregunta: *qué imagen se ve en esta salida y cómo
es*. Es dueño de las superficies layer-shell, decodifica y recorta imágenes
estáticas, anima transiciones y sigue los cambios de espacio de trabajo a través
del compositor.

## Asignaciones

Cada pintado guarda una asignación, un archivo TOML por monitor:

```toml
# ~/.config/lugwall/wallpapers/DP-1.toml
[workspaces]
"1" = "/home/u/walls/hero.jpg"
"3" = "/home/u/walls/forest.png"
```

```bash
lugwall set ~/walls/hero.jpg                 # espacio 1, primer monitor
lugwall set ~/walls/hero.jpg -m DP-1 -w 3    # salida y espacio concretos
lugwall wallpaper get -m DP-1 -w 3
lugwall wallpaper list
```

Un espacio de trabajo sin asignación conserva lo que ya está en pantalla. El
demonio no adivina la imagen de otro espacio, porque eso mostraría un fondo
equivocado durante una animación del compositor.

El directorio de asignaciones es `[wallpaper] dir`
(`$XDG_CONFIG_HOME/lugwall/wallpapers` por defecto). Las escrituras son atómicas.
Los clientes programáticos pueden actualizar todo el conjunto de espacios de un
monitor en una sola operación con el
[método IPC `wallpaper.set_batch`](../../reference/ipc/#métodos); la CLI no tiene
verbo de lote.

## Qué hace un `set`

```text
pinta el fondo
  → extrae una paleta
    → escribe palette.json
      → renderiza cada plantilla configurada
```

`lugwall set --wallpaper-only` termina después de pintar. `--only-if-missing`
hace que la llamada no haga nada en un espacio que ya tiene asignación, que es lo
que necesita un barrido de siembra.

:::caution
Un segundo `set` es un segundo pintado, incluida la transición. Para actualizar
los colores después de cambiar de espacio de trabajo, ejecuta
`lugwall palette generate`: regenera el JSON y las plantillas sin volver a pintar.
:::

## Previsualizaciones

```bash
lugwall wallpaper preview ~/walls/other.jpg -m DP-1   # no se guarda
lugwall wallpaper preview-clear -m DP-1               # restaura la asignación
```

## Transiciones

```toml
[wallpaper]
transition = "slide"   # slide | fade | zoom | blur | wipe | circle | split | none (alias: cut)
duration_ms = 600      # 50..2000
easing = "ease-in-out" # linear | ease-in | ease-out | ease-in-out
```

`transition` es la animación de cada pintado: un `set` explícito, una
previsualización y un cambio de espacio de trabajo. `lugwall wallpaper transition
[NAME]` imprime o cambia la transición del demonio en ejecución; añade
`--easing CURVE` y/o `--duration-ms MS` para cambiar la curva de progreso o la
duración visible. Sin opciones imprime los tres valores. Los cambios se escriben
de forma atómica en `config.toml` (conservando comentarios y claves no
relacionadas), así que el archivo de configuración y el demonio en ejecución
comparten una única fuente de verdad entre reinicios.

Los efectos son:

- `slide`: saca el fotograma anterior mientras entra el nuevo. La dirección sigue
  el orden de los espacios de trabajo.
- `fade`: funde el anterior con el nuevo.
- `zoom`: agranda ligeramente el fotograma anterior alrededor del centro mientras
  aparece el nuevo.
- `blur`: desenfoca progresivamente el fotograma anterior (un desenfoque de caja
  grueso preparado una vez por transición) y funde hacia el nuevo.
- `wipe`: revela el nuevo fotograma tras un borde en movimiento desde un lado.
  La dirección sigue el orden de los espacios de trabajo.
- `circle`: revela el nuevo fotograma mediante un círculo que crece desde el
  centro.
- `split`: revela el nuevo fotograma mediante dos secciones en movimiento desde
  lados opuestos; la dirección intercambia los lados desde los que se abren las
  dos secciones.
- `none` (alias `cut`): dibuja el nuevo fotograma de una vez, sin animación.

`easing` usa por defecto el cúbico simétrico `ease-in-out`; también están
disponibles `ease-in`, `ease-out` (el cúbico de salida de versiones anteriores)
y `linear`.

`duration_ms` usa por defecto `600` para que cada efecto y curva sigan siendo
perceptibles durante la navegación normal entre espacios. Controla la línea
temporal de la animación, no un plazo estricto de principio a fin:

- **Preparación:** la preparación del efecto (el búfer de desenfoque y las
tablas) se ejecuta antes de arrancar el reloj de la animación y suma latencia.
- **Animación:** el progreso sigue el tiempo real transcurrido frente a plazos
nominales de 60 Hz. Si el renderizado se retrasa, las muestras intermedias
atrasadas se omiten en lugar de alargar la línea temporal. El fotograma nuevo
exacto se renderiza con progreso 1.0 en el punto final de la línea temporal.
- **Finalización:** el tiempo total hasta que vuelve la última llamada al
backend también incluye el renderizado síncrono, el envío al backend y los
retrasos de planificación del sistema operativo. Una llamada al backend
completada no demuestra que el compositor la haya presentado ni que haya
coincidido con un vblank.

:::note
El compositor ya anima un cambio de espacio de trabajo. Lugwall anima ese
cambio una vez; las dos reafirmaciones posteriores del demonio son repintados
forzados con corte (espaciados por `settle / 2`) que corrigen un fotograma
sustituido por la instantánea previa del compositor. Los repintados duplicados
por eventos de un destino ya mostrado se omiten.
:::

### Transiciones concurrentes

Cada cambio de espacio aceptado inicia su propia transición en cuanto sus medios
están listos. Los cambios de espacio no cancelan transiciones anteriores y una
transición nueva nunca reinicia, congela ni modifica el progreso de otra ya en
curso. Las transiciones no esperan en una cola FIFO de animación.

Por defecto hay como máximo **10 transiciones activas** globalmente. Cuando una
transición recién preparada superaría el límite, se descarta la transición activa
más antigua y la nueva empieza de inmediato; las demás transiciones activas
conservan su progreso y terminan normalmente. Una transición descartada libera
inmediatamente sus fotogramas, objetivos de render y estado de reproducción sin
referencias. No existe una cola de transiciones sin límite.

Varias transiciones activas en un monitor se componen de forma determinista: el
destino aceptado más reciente es la capa opaca visible, las transiciones antiguas
siguen avanzando de forma independiente pero nunca sobrescriben un destino más
nuevo, y se presenta un único fotograma coherente por llamada de fotograma
disponible del compositor. El fondo final del espacio y la paleta del monitor
enfocado convergen al destino aceptado más reciente.

`status.runtime.counters` registra `started_transitions`,
`completed_transitions`, `discarded_transitions`, `failed_transitions`,
`released_transitions` y `max_concurrent_transitions`; las transiciones activas
se listan por salida en `status.runtime.outputs.<output>.active_transitions`.

## Aceleración por hardware

```toml
[graphics]
backend = "auto"   # auto | cpu | gpu
```

`LUGWALL_GRAPHICS_BACKEND` sobrescribe la clave. La compilación empaquetada
incluye el backend GPU; una compilación solo CPU sigue renderizando todos los
efectos.

- `auto` usa el renderizador CPU de bajo consumo y escribe fotogramas por
  `wl_shm`. Cargar un controlador Vulkan cuesta unas 30 MiB de páginas de
  bibliotecas compartidas antes de decodificar ninguna imagen, así que Vulkan es
  una elección explícita.
- `cpu` se comporta como `auto` en el renderizador y nunca carga Vulkan.
- `gpu` exige una GPU física. Si falla la inicialización, el demonio informa un
  error claro al arrancar en lugar de fingir aceleración. Si al compositor le
  falta un formato DMA-BUF compartido, la GPU renderiza igualmente y cada
  fotograma se lee de vuelta para presentarlo por `wl_shm`;
  `graphics.presentation` lo indica.

El backend se elige al arrancar el demonio. `lugwall reload` actualiza la
configuración de fondos, paleta y plantillas pero conserva el renderizador en
marcha; reinicia el demonio tras cambiar `graphics.backend` o `[wallpaper] dir`
(el directorio de asignaciones se fija al abrir el motor).

### Qué se ejecuta en la GPU

- Ajuste cover-fit: el mismo recorte central y filtros que la ruta CPU
  (Lanczos3 al ampliar, Triangle al reducir), en dos pasadas separables en VRAM.
- Todos los efectos de transición (`slide`, `fade`, `zoom`, `blur`, `wipe`,
  `circle`, `split`) y la preparación única del desenfoque, renderizados desde
  texturas GPU a un destino GPU.
- Presentación: cuando el compositor admite `zwp_linux_dmabuf_v1`, la textura
  renderizada se copia a un DMA-BUF con triple búfer (exportado con un
  modificador de formato DRM negociado a partir de la retroalimentación DMA-BUF
  v4+ por defecto y sus tranches de dispositivo, o de los eventos heredados de
  formato/modificador) y se adjunta a la superficie layer-shell existente. Los
  fotogramas nunca vuelven a memoria CPU. El dispositivo físico Vulkan se empareja
  con los dispositivos DRM preferidos del compositor cuando
  `VK_EXT_physical_device_drm` los informa, en lugar de tomar siempre la primera
  GPU enumerada.
- Sincronización: si se anuncia `wp_linux_drm_syncobj_manager_v1` y se puede
  abrir una línea temporal syncobj DRM en el nodo de render exacto que informa
  Vulkan, el cliente usa puntos de timeline explícitos de
  adquisición/liberación; en caso contrario (incluido un fallo al configurar la
  sincronización explícita) usa la sincronización DMA-BUF implícita con
  seguimiento de ranuras por `wl_buffer.release`. Las ranuras retiradas quedan
  asociadas a la sesión de líneas temporales con la que se confirmaron y se
  recuperan según los puntos de liberación de esa sesión, incluso tras reiniciar
  la superficie.
- La decodificación de imágenes y la extracción de paleta se quedan en la CPU:
  la decodificación es la etapa de entrada compartida y el trabajo de paleta
  corre sobre una miniatura de 160 px, donde una transferencia a GPU costaría más
  que la propia computación. Por eso ambos backends producen paletas idénticas.
- Los cortes presentan directamente el fotograma entrante. Las transiciones
  animadas renderizan cada fotograma en el destino de trabajo (incluido el
  fotograma entrante exacto al final de la línea temporal) y después lo copian al
  búfer de presentación DMA-BUF; no hay lectura de vuelta a CPU, pero cada
  fotograma animado hace una copia GPU a GPU por capa.

La salida GPU coincide con la referencia CPU dentro del redondeo: los
fotogramas de escala y transición difieren como máximo en un nivel de 8 bits en
las pruebas hasta 1080p (`max <= 1`, error absoluto medio inferior a 0,5 en
escala y 0,05 en transiciones); los extremos y las máscaras de círculo son
exactos.

### Diagnóstico y fallos

`lugwall status --json` incluye un objeto `graphics`:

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

`presentation` es uno de `dmabuf (explicit sync)`, `dmabuf (implicit sync)`,
`wl_shm`, `wl_shm (gpu readback)`, `headless` o `headless (gpu readback)`. El
`lugwall status` legible imprime `graphics: …` con el renderizador seleccionado
y el método de presentación.

Si un renderizado GPU falla después del arranque (por ejemplo, pérdida del
dispositivo), el motor registra el error, limpia sus fotogramas GPU en caché y
repinta con el renderizador CPU; `graphics.selected` pasa a `cpu` y
`fallback_reason` guarda el error. Si la presentación DMA-BUF falla en una
salida, esa salida pasa a lectura de vuelta `wl_shm` y se queda ahí. Si la
configuración de sincronización explícita falla antes de confirmar nada, la
conexión reintenta DMA-BUF implícito en lugar de descartar toda la ruta DMA-BUF.
Los fallos de asignación y los modificadores no soportados nunca abortan un
pintado.

### Requisitos y solución de problemas

- Un cargador de Vulkan (`libvulkan.so.1`) y un controlador Vulkan de hardware
  funcional (Mesa RADV/ANV o el controlador del fabricante). Los rasterizadores
  por software `llvmpipe`/`lavapipe` de Mesa se rechazan.
- Un compositor wlroots que exponga `zwlr_layer_shell_v1`, opcionalmente
  `zwp_linux_dmabuf_v1` (se prefiere la retroalimentación DMA-BUF v4+ por
  defecto; también se manejan los eventos heredados de formato/modificador
  v1–v3) para DMA-BUF en GPU; servidores sin modificador común vuelven al backend
  CPU en `auto` o a lectura `wl_shm` en `gpu`. La sincronización explícita
  necesita además `linux-drm-syncobj-v1`, soporte de timeline syncobj DRM y un
  nodo de render DRM coincidente de `VK_EXT_physical_device_drm`.
- `graphics.backend = "gpu"` falla al arrancar si no hay una GPU física
  utilizable; usa `auto` o `cpu` para seguir en CPU.
- Si `status` muestra `selected: "cpu"` inesperadamente, lee
  `fallback_reason`: las causas habituales son un controlador Vulkan ausente, un
  dispositivo solo software, un compositor sin `linux-dmabuf` o ningún
  modificador de formato DRM común.
- Fuerza la ruta CPU en cualquier momento con `LUGWALL_GRAPHICS_BACKEND=cpu`.

:::note
Medido en la máquina de desarrollo (Ryzen 5 5600G, Radeon Vega/RADV, Hyprland
0.57.2): el ajuste cover-fit es aproximadamente 3,9–15,4× más rápido en GPU
incluyendo la subida de la fuente, las transiciones van de ~1,9× para
slide/wipe/split simples a 4K hasta ~10× para zoom/blur, el pintado de extremo a
extremo ~1,1×/1,6×/1,8× más rápido a
1080p/1440p/4K, y un cambio dual 1440p+1080p ~1,2× más rápido. Los fotogramas
simples de `slide`/`wipe`/`split` a 1080p son
ligeramente más lentos por fotograma en GPU (unos 0,7–0,9×) por la sobrecarga de
envío/sincronización; `auto` se basa en capacidades (disponibilidad de DMA-BUF),
no en un heurístico de tamaño por carga, y `cpu` sigue disponible. Los tres
ejemplos de benchmark son reproducibles:

```bash
cargo run --release -p lugwall-wallpaper --features live,gpu --example graphics_bench
cargo run --release -p lugwall-wallpaper --example transition_bench
cargo run --release -p lugwall-colors --example palette_bench
```
:::

## Cambio de espacio de trabajo

Con Hyprland, el demonio observa
`$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket2.sock` y reacciona a
los eventos `focusedmon`, `workspace`, `moveworkspace`, `monitor*`,
`createworkspace` y `destroyworkspace`; después repinta cada monitor para su
espacio visible. `LUGWALL_SETTLE_MS` fija la ventana de asentamiento en
milisegundos (por defecto `500`); las dos pasadas de reafirmación posterior a un
cambio están espaciadas por `settle / 2` (250 ms por defecto). El descubrimiento
de monitores ejecuta `hyprctl monitors -j`, así que `hyprctl` debe estar en `PATH`.

En otro compositor, las asignaciones por monitor y por espacio siguen
funcionando y se mantienen aplicadas; solo se pierde el seguimiento automático.
Consulta [Limitaciones](../../reference/limitations/).

## Fondos animados

Los fondos GIF y de vídeo los decodifica nativamente Lugwall con las bibliotecas
de FFmpeg; no se lanza ningún proceso reproductor externo. Un hilo decodificador
acotado por `(monitor, ruta)` activo produce fotogramas inmutables con marca de
tiempo, entra al mismo compositor concurrente de transiciones que las imágenes
estáticas y repite en bucle al llegar al final. Los medios animados siguen
decodificándose mientras una transición activa los referencia como origen o
destino, y se detienen al liberarse. La paleta muestrea un póster codificado
nativamente (o la imagen estática). `lugwall status --json` informa
`"player": "native"` y `runtime.outputs.<monitor>.playback_paths` /
`playback_frames_decoded/presented/dropped/errors`. El audio del vídeo no se
reproduce.

## Modo degradado

Una compilación sin la característica `live`, o una sesión sin un compositor
compatible, sigue guardando asignaciones, sondeando/preparando medios de forma
nativa, generando paletas y renderizando plantillas, pero nada llega a la
pantalla. `lugwall status` informa
`degraded: true` y nombra el backend del fondo; el bloque `graphics` informa el
renderizador seleccionado y el método de presentación (por ejemplo `headless` o
`headless (gpu readback)`).
