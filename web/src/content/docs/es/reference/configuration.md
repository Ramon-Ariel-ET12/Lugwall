---
title: Configuración
description: Cada clave de config.toml, su valor por defecto y las variables de entorno que la sobrescriben.
---

Un archivo: `$XDG_CONFIG_HOME/lugwall/config.toml` (por defecto
`~/.config/lugwall/config.toml`). `$LUGWALL_CONFIG` sobrescribe la ruta. Un
archivo ausente significa los valores documentados por defecto, así que una
configuración de dos líneas es válida.

Rutas: un `~` inicial se expande contra `$HOME`, una ruta absoluta se conserva y
una ruta relativa se resuelve contra el directorio que contiene `config.toml`.

:::note
Las claves desconocidas se ignoran para que una configuración antigua siga
cargándose. Los valores que el cargador valida (por ejemplo `palette.contrast`)
son errores, y `duration_ms` se limita a 50..2000. Un nombre de plantilla sin
`input_path` solo puede contener letras, dígitos y `_`, porque también es la clave
de búsqueda en el catálogo; un nombre tipo ruta requiere `input_path`. Usa
`lugwall config get <key>` para ver el valor efectivo y su origen.
:::

`lugwall config get [key]` imprime cada valor efectivo con su origen
(`file:…`, `env`, `default`); una clave desconocida es un error (salida 2).
`LUGWALL_TEMPLATES_DIR` cambia el valor efectivo de `theme.templates_dir`, pero
ese override se muestra con origen `default` o `file:…` en lugar de `env`.

## Referencia

```toml
[wallpaper]
# dir = "~/.config/lugwall/wallpapers"   # archivos de asignación, uno por monitor
preload_threads = 0                       # aceptado por compatibilidad; precarga de píxeles desactivada
transition = "slide"                      # slide | fade | zoom | blur | wipe | circle | split | none
                                           # none acepta el alias cut
duration_ms = 600                         # 50..2000 ms
easing = "ease-in-out"                    # linear | ease-in | ease-out | ease-in-out

[graphics]
backend = "auto"                          # auto | cpu | gpu

[palette]
scheme = ""                               # "" = por defecto; vibrant | expressive
                                          # | neutral | monochrome
contrast = 0.0                            # -1.0 .. 1.0
cache = true                              # caché de paleta por contenido

[theme]
variant_mode = "auto"                     # auto | dark | light
# templates_dir = "~/.config/lugwall/templates"

[templates.<name>]
input_path = "…"   # opcional; por defecto el nombre se busca en el catálogo
output_path = "…"  # opcional; omitido = parcial solo para inclusión
index = 0          # orden de renderizado, menor primero, empates por nombre
in_place = false   # conserva el inodo para que un observador mantenga su vigilancia
pre_hook = "…"     # sh -c, antes de escribir, cuando cambian los bytes
post_hook = "…"    # sh -c, después de escribir, cuando cambian los bytes
```

`variant_mode` decide qué asignación usa la paleta:

- `auto` sigue a la imagen: una imagen clara produce la asignación clara y una
  oscura, la oscura.
- `dark` / `light` fuerzan una asignación independientemente de la imagen.

Un `lugwall theme set dark|light` explícito (servido por el demonio) sobrescribe
`variant_mode` hasta `lugwall theme set auto`; se persiste en
`~/.cache/lugwall/state.json`.

## Variables de entorno

| Variable | Efecto |
|---|---|
| `LUGWALL_CONFIG` | Ruta del archivo de configuración. |
| `LUGWALL_TRANSITION` | `slide` \| `fade` \| `zoom` \| `blur` \| `wipe` \| `circle` \| `split` \| `none` (alias `cut`). |
| `LUGWALL_EASING` | `linear` \| `ease-in` \| `ease-out` \| `ease-in-out`. |
| `LUGWALL_DURATION_MS` | Duración visible de la animación en milisegundos, entero `50`..`2000`. |
| `LUGWALL_GRAPHICS_BACKEND` | `auto` \| `cpu` \| `gpu`. |
| `LUGWALL_VARIANT_MODE` | `auto` \| `dark` \| `light`. |
| `LUGWALL_WALLPAPER_DIR` | Directorio de fondos. |
| `LUGWALL_TEMPLATES_DIR` | Directorio de plantillas del usuario. |
| `LUGWALL_SYSTEM_TEMPLATES_DIR` | Lista separada por dos puntos que reemplaza los directorios de plantillas del sistema (para instalaciones sin paquete). |
| `LUGWALL_SETTLE_MS` | Ventana de asentamiento en milisegundos para las reafirmaciones tras un cambio de espacio (por defecto `500`); las pasadas se espacian por la mitad de este valor. |
| `LUGWALL_DEBUG` | Traza las decisiones de los motores y las métricas de animación en stderr. |

`LUGWALL_IMAGE` y `LUGWALL_WALLPAPER` no son entradas de configuración:
Lugwall las define para los procesos de hook con la ruta o el color de origen de
la paleta.

`transition` es la animación de cada pintado: un `lugwall set` explícito, una
previsualización y un cambio de espacio de trabajo. Un cambio es un pintado: un
cliente que vuelve a aplicar la paleta llamando otra vez a `set` repetiría la
animación después de que el espacio cambió, así que la paleta debe regenerarse con
`lugwall palette generate`, que escribe el JSON y las plantillas sin pintar.

Cada cambio de espacio aceptado inicia su propia transición en cuanto sus medios
están listos; un cambio nuevo no cancela ni reinicia el progreso de una
transición ya iniciada. Por defecto hay como máximo 10 transiciones activas
globalmente. En ese límite se descarta de inmediato la transición activa más
antigua y empieza la nueva; las demás transiciones activas siguen avanzando y
liberan sus recursos al completarse. No existe una cola FIFO de animación.
Consulta [Transiciones concurrentes](../../guides/wallpapers/#transiciones-concurrentes).

`easing` se aplica al progreso normalizado antes de que cualquier efecto renderice
un fotograma. Por defecto es la curva cúbica simétrica `ease-in-out`; `ease-out`
conserva la curva de salida de versiones anteriores, `ease-in` acelera y `linear`
desactiva la curva. Los valores explícitos de `easing`/`duration_ms` ya presentes
en `config.toml` se conservan.

`duration_ms` controla solo la línea temporal de la animación; la preparación
del efecto y el envío síncrono al backend añaden latencia de finalización. El
valor por defecto es `600 ms` para que cada efecto y curva sigan siendo visibles
al navegar entre espacios. `wallpaper.transition` en tiempo de ejecución persiste
`transition`, `easing` y `duration_ms` en `config.toml` de forma atómica,
conservando comentarios y claves no relacionadas. Consulta
[Transiciones](../../guides/wallpapers/#transiciones) para el modelo de tiempos.

`graphics.backend` elige el renderizado y la presentación del fondo:

- `auto` (por defecto) usa el renderizador CPU de bajo consumo y presenta por
  `wl_shm`. Cargar un controlador Vulkan cuesta unas 30 MiB de páginas de
  bibliotecas compartidas antes de decodificar ninguna imagen, lo que rompería el
  presupuesto de memoria estática; Vulkan por hardware es una elección explícita.
- `cpu` fuerza el renderizador CPU y nunca inicializa Vulkan.
- `gpu` exige una compilación con la característica `gpu` y una GPU por
  hardware; un fallo de inicialización es un error de arranque. Si el compositor
  no comparte ningún formato DMA-BUF utilizable, renderiza igualmente en GPU y
  presenta mediante lectura de vuelta `wl_shm`, indicado en
  `graphics.presentation`. Una compilación solo con `--features live` presenta
  fotogramas CPU mediante `wl_shm`; las compilaciones empaquetadas usan
  `live,gpu`.

La extracción de paleta y la decodificación de imágenes se quedan en la CPU
para ambos backends. El backend gráfico se elige al arrancar el demonio;
`lugwall reload` no lo sustituye y rechaza un cambio de `[wallpaper] dir`
(«changing [wallpaper] dir requires a daemon restart»). Reinicia el demonio tras
cambiar cualquiera de las dos claves. Consulta
[Aceleración por hardware](../../guides/wallpapers/#aceleración-por-hardware).

:::caution
`pre_hook` y `post_hook` se ejecutan con `sh -c` desde el directorio que contiene
`config.toml` y agotan su tiempo a los 10 segundos; los hooks que agotan el
tiempo tienen su grupo de procesos matado. `{{ image }}`/`{{ wallpaper }}` se
pasan mediante expansiones de entorno `$LUGWALL_IMAGE`/`$LUGWALL_WALLPAPER`,
no insertados en el código de shell. La salida estándar se descarta y los
errores se limitan a 64 KiB; hay un filtro `shell_quote` para otros valores no
confiables. Los hooks solo se ejecutan cuando cambian los bytes renderizados,
pero un hook lento retrasa la siguiente publicación.
:::

`XDG_CONFIG_HOME`, `XDG_CACHE_HOME`, `XDG_DATA_DIRS` y `XDG_RUNTIME_DIR` se
respetan como siempre (los directorios de plantillas del sistema vienen de
`XDG_DATA_DIRS`, por defecto `/usr/local/share:/usr/share`).

El directorio de fondos, los archivos de asignación por monitor, la caché de
paletas, el JSON de paleta, el archivo de estado y los directorios de plantillas se
pueden sobrescribir con estas variables o con las claves anteriores; nada está
codificado a `/usr/share`.

## Archivos que escribe Lugwall

| Ruta | Contenido |
|---|---|
| `$XDG_CONFIG_HOME/lugwall/wallpapers/<monitor>.toml` | Espacio de trabajo → ruta del fondo. |
| `$XDG_CACHE_HOME/lugwall/palette.json` | El documento de paleta exportado. |
| `$XDG_CACHE_HOME/lugwall/palette/<digest>.json` | Entradas de la caché de paletas. |
| `$XDG_CACHE_HOME/lugwall/posters/` | Primeros fotogramas de fondos animados. |
| `$XDG_CACHE_HOME/lugwall/state.json` | Variante, override explícito, secuencia de eventos, última cadena. |
| `$XDG_CONFIG_HOME/lugwall/templates/` | Copias iniciales de las plantillas por defecto (`lugwall template init` o la siembra del demonio). |
| Rutas de tus entradas `[templates.<name>]` | Los archivos renderizados. |

No se escribe nada fuera de los directorios XDG del usuario, excepto los
`output_path` de la configuración.
