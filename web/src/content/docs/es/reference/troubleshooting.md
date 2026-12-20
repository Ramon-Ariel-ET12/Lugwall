---
title: Solución de problemas
description: Diagnostica fallos de arranque del demonio, compositor, gráficos, paletas y plantillas.
---

Empieza por el estado que informa el demonio en lugar de adivinar:

```bash
lugwall status
lugwall status --json
lugwall config get
lugwall template list --defaults
```

Define `LUGWALL_DEBUG=1` para trazar en stderr las decisiones de los motores, los
pintados, las animaciones y el descubrimiento con `hyprctl monitors -j`. Para la
unidad de systemd, lee `journalctl --user -u lugwall.service -f`; para una
ejecución en primer plano, usa `lugwall daemon run --foreground`.

## Demonio e IPC

**`daemon unreachable at … (start it with lugwall daemon run)` (código de salida 3)**

Ningún demonio vivo responde en el socket. Inícialo con `lugwall daemon run` o
con la unidad de usuario. El socket por defecto es
`$XDG_RUNTIME_DIR/lugwall/lugwall.sock` (alternativas:
`$HOME/.cache/lugwall/lugwall.sock` y después
`/run/user/<uid>/lugwall/lugwall.sock`). Si el demonio usa un `--socket`
personalizado, pasa la misma ruta a `lugwall` o al cliente.

Un archivo de socket obsoleto solo se reemplaza cuando pertenece al usuario actual
y ningún demonio vivo responde a `ping`; una ruta que no es un socket o un enlace
simbólico se rechaza. Si el arranque informa un error de protocolo o permisos,
comprueba la propiedad y los permisos del socket (`0600`).

**`another daemon owns …` o `another daemon is starting or running for …`**

Solo un demonio puede ser dueño de un socket. Detén la instancia existente con
`lugwall daemon stop` o `lugwall daemon restart`. No habilites la unidad de
systemd y además inicies el demonio desde el autostart del compositor: elige una
opción. Una segunda instancia falla antes de tocar el estado del demonio en
marcha.

**`no readiness signal within 15s; stopping the daemon`**

El lanzador en segundo plano mató al demonio porque nunca informó de que estaba
listo. El arranque incluye cargar la configuración, cargar el estado, sembrar
plantillas, preparar el socket y la primera pasada de paleta/pintado (el pintado
inicial espera hasta 10 s antes de informar de que está listo con una
advertencia). Un hook de arranque lento o una primera decodificación grande pueden
superar el límite de 15 s del lanzador. Revisa el registro del demonio, corrige o
reduce el hook, o ejecuta `lugwall daemon run --foreground` para ver el error de
arranque. Una configuración inválida, un archivo de estado ilegible y un socket
propiedad de otro demonio se manifiestan como una salida distinta de cero con el
mensaje real.

**`invalid value for …` / `cannot parse config file …`**

El cargador ignora las claves desconocidas, pero valida `palette.contrast`
(-1.0..1.0), la escritura de transición/easing/backend/variante y los nombres de
plantilla sin `input_path` (solo letras, dígitos y `_`). `wallpaper.duration_ms`
se limita a 50..2000 en lugar de rechazarse. Ejecuta `lugwall config get` para
ver los valores efectivos y su origen (`file:…`, `env`, `default`), y
`lugwall config path` para confirmar qué archivo se está usando. Tanto
`--config PATH` como `LUGWALL_CONFIG` cambian la ruta; las rutas relativas dentro
del archivo se resuelven contra el directorio que lo contiene.

**Falla `lugwall reload`**

La recarga conserva la configuración activa anterior y no avanza la paleta cuando
falla un renderizado de plantilla; el error nombra los componentes que fallaron.
Cambiar `[wallpaper] dir` se rechaza con `changing [wallpaper] dir requires a
daemon restart`; reinicia el demonio en su lugar. `reload` también conserva el
renderizador gráfico en marcha.

## Compositor, cambio de espacio y modo degradado

**`lugwall status` informa `degraded: true` o `wallpaper: degraded (no compositor)`**

El demonio se ejecuta pero no puede pintar píxeles. Las causas incluyen una
compilación sin la característica `live` (`graphics.fallback_reason` dice
`built without the live feature`) o ningún compositor layer-shell accesible
(`no compositor: …`). La compilación empaquetada activa `live`; comprueba que
`WAYLAND_DISPLAY` llega al demonio (para la unidad de systemd, importa el entorno
o inícialo desde el autostart del compositor). Las asignaciones, la generación de
paletas, `palette.json` y las plantillas siguen funcionando en modo degradado;
solo falta la presentación.

**No se siguen los cambios de espacio de trabajo**

El seguimiento automático es específico de Hyprland. El observador necesita
`HYPRLAND_INSTANCE_SIGNATURE` y `XDG_RUNTIME_DIR`, y lee
`$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket2.sock` (con
`socket2.sock` como alternativa). El descubrimiento de monitores ejecuta
`hyprctl monitors -j`, así que `hyprctl` debe estar en el `PATH` del demonio. En
otro compositor, asigna fondos explícitamente por salida/espacio; las entradas
siguen aplicadas pero no cambian automáticamente. Con `LUGWALL_DEBUG=1`, el
registro muestra `discover (hyprctl monitors -j)` y las trazas de cambio.

**Suena un segundo deslizamiento tras un cambio de espacio**

Probablemente un cliente vuelve a llamar a `lugwall set` (o `wallpaper.set`)
para refrescar los colores. Cada `set` es un nuevo pintado, incluida la
transición. Refresca los colores con `lugwall palette generate`: regenera
`palette.json` y las plantillas sin tocar el motor de fondos. Las reafirmaciones
posteriores del demonio son repintados forzados con corte que corrigen su propio
fotograma sin repetir la transición.

## Aceleración por hardware

**`status` muestra `selected: "cpu"` aunque se espera aceleración GPU**

Lee `graphics.fallback_reason` en `lugwall status --json`. Los valores habituales
son:

| Motivo | Significado y solución |
|---|---|
| `compositor lacks zwp_linux_dmabuf_v1` | `auto` necesita presentación DMA-BUF; el compositor no la anuncia. Usa `cpu`, o `gpu` para renderizar en GPU y presentar mediante lectura `wl_shm`. |
| `GPU unavailable: …` | No hay un dispositivo Vulkan de hardware utilizable (falta cargador/controlador, o es un rasterizador por software como `llvmpipe`/`lavapipe`, que se rechaza). Instala un controlador Vulkan de hardware. |
| `no common DMA-BUF format modifier between GPU and compositor` | La GPU y el compositor no comparten ningún formato/modificador DRM utilizable. Usa `auto`/`cpu`, o `gpu` para presentación `wl_shm (gpu readback)`. |
| `DMA-BUF setup failed: …` | Falló la conexión o negociación de la ruta DMA-BUF de la GPU; el motor volvió a CPU. |
| `built without the gpu feature` / `built without the live feature` | El binario se compiló sin esa característica; usa el paquete o compila con `--features live` (presentación CPU) o `--features live,gpu`. |
| `no compositor: …` | Sin conexión Wayland en vivo; el backend es headless. |

**`graphics.backend = "gpu"` falla al arrancar**

`gpu` exige un dispositivo Vulkan de hardware; informa un error claro de
inicialización en lugar de volver atrás. Instala `vulkan-icd-loader` y un
controlador (por ejemplo `vulkan-radeon`, `vulkan-intel`, `vulkan-nouveau` o
`nvidia-utils`), o usa `auto`/`cpu`. Si el arranque tiene éxito, revisa
`graphics.presentation`: `wl_shm (gpu readback)` significa que el compositor no
tenía un modificador DMA-BUF común, así que los fotogramas se leen de vuelta a la
CPU para presentarlos.

**Cambiar `graphics.backend` no tiene efecto**

El renderizador se selecciona al arrancar el demonio. `lugwall reload` informa
del nuevo valor `requested` pero conserva el renderizador `selected` en marcha;
reinicia el demonio. Un fallo GPU en tiempo de ejecución pasa a CPU y registra el
error en `fallback_reason`; un fallo DMA-BUF en una salida vuelve a lectura
`wl_shm` para esa salida. Fuerza CPU con `LUGWALL_GRAPHICS_BACKEND=cpu` o
`graphics.backend = "cpu"`.

## Paletas y medios

**`ffmpeg is not installed (it is needed for a video's first frame)`**

Las cadenas de paleta del demonio muestrean el póster decodificado nativamente,
pero `lugwall palette generate <vídeo>` directo usa el ejecutable `ffmpeg`
(límite de 15 s). Instala `ffmpeg`, o usa una imagen estática, un GIF o un cambio
de espacio del demonio.

**`animated_supported` es falso / errores del decodificador nativo**

`lugwall status --json` informa `"player": "native"` y
`runtime.outputs.<monitor>.playback_paths`,
`playback_frames_decoded/presented/dropped` y `playback_errors`. Las asignaciones
animadas necesitan las bibliotecas compartidas de FFmpeg en ejecución (paquete
`ffmpeg`) y en compilación (`pkg-config` más cabeceras de desarrollo de FFmpeg).
Si falta una biblioteca, la validación/preparación falla explícitamente; un error
del decodificador durante la reproducción mantiene el último fotograma válido en
pantalla. No hay ningún proceso `mpvpaper`.

**Errores de extracción de paleta**

Errores como `cannot read image …`, `cannot decode …`, `invalid color '…'` o
`no opaque pixels` identifican la etapa que falla. Los límites de extracción son
64 MiB de entrada codificada, 64.000.000 de píxeles decodificados y 64 MiB para el
primer fotograma de vídeo; los píxeles con alfa inferior a 128 se ignoran.
Comprueba la ruta, el formato y el nombre hexadecimal/de color (el argumento
`--color` también acepta los nombres básicos documentados).

**La caché de paletas no refleja una edición**

La caché se direcciona por contenido: bytes de la imagen, esquema y contraste. Usa
`lugwall cache info` para inspeccionarla, `lugwall cache clear palette|posters|all`
para limpiarla, `--no-cache` para una llamada a `palette generate`, o
`[palette] cache = false`.

## Plantillas y temas

**`template '<name>' not found (looked in …)`**

No se pudo resolver el archivo de origen de la entrada. Ejecuta
`lugwall template list` para ver cada entrada, su origen/entrada resuelta y el
error; `--defaults` lista los ejemplos del sistema disponibles. Asegúrate de que
`lugwall template init` ha sembrado el directorio del usuario, o revisa
`[theme] templates_dir`, `LUGWALL_TEMPLATES_DIR` y
`LUGWALL_SYSTEM_TEMPLATES_DIR` / `$XDG_DATA_DIRS`. Un `input_path` explícito
ausente recurre a la búsqueda por el nombre de la entrada; un nombre tipo ruta
requiere `input_path`.

**`template '<name>': undefined value`**

MiniJinja funciona con valores indefinidos estrictos: una errata como
`{{ colors.primry.hex }}` o un campo no soportado es un error en lugar de una
cadena vacía. Revisa el contexto y los nombres de rol en
[Plantillas](../../guides/templates/#contexto) y
[Mapeo de paleta](../../guides/palette/#roles). Para emitir un `{{` literal, usa
`{{ "{{" }}`.

**Un cambio de tema falló y los archivos quedaron en la versión anterior**

La publicación del tema es transaccional. Todas las entradas se resuelven,
compilan y renderizan primero; los archivos cambiados (incluido `palette.json`) se
preparan y publican juntos. Una plantilla ausente, un error de renderizado, un hook
fallido o un error de publicación aborta el lote y revierte los archivos ya
reemplazados. Los componentes que fallan nombran la causa (`render`, `hooks` o la
entrada); corrígela y vuelve a ejecutar `lugwall template render` o
`lugwall palette generate`.

**Un hook falla o agota el tiempo**

Los hooks se ejecutan con `sh -c` desde el directorio que contiene `config.toml`,
con un límite de 10 segundos y matando el grupo de procesos. La salida estándar se
descarta y los errores se capturan hasta 64 KiB; los fallos informan del componente
`hooks` y hacen fallar la pasada de tema. Los hooks solo se ejecutan cuando
cambian los bytes renderizados. Usa `$LUGWALL_IMAGE` / `$LUGWALL_WALLPAPER` (o
`{{ image }}` / `{{ wallpaper }}`, que en los hooks son expansiones de entorno
seguras para shell) y el filtro `shell_quote` para otros valores no confiables.
Corrige el comando o elimina el hook.

## Obtener más detalle

- `lugwall config get [key]` — valores efectivos y origen (`file:…`, `env`,
  `default`; `LUGWALL_TEMPLATES_DIR` no se etiqueta como `env`); las claves
  desconocidas salen con código 2.
- `lugwall status --json` — estados de los motores, detalles de etapas de
  `last_pipeline`, objeto `graphics` (renderizador solicitado/seleccionado,
  presentación, capacidades, `fallback_reason`), versión y tiempo activo.
- `lugwall events` — suscríbete a las notificaciones del demonio;
  `pipeline.failed` lleva `stage` y `detail`.
- `lugwall daemon run --foreground` — ejecución adjunta con registro en la
  terminal.
