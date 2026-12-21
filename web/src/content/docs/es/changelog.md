---
title: Registro de cambios
description: Historial de versiones de Lugwall, de la más reciente a la más antigua.
tableOfContents:
  minHeadingLevel: 2
  maxHeadingLevel: 2
---

Todos los cambios notables de Lugwall se registran aquí. El formato sigue
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) y el proyecto usa
[Versionado semántico](https://semver.org/spec/v2.0.0.html).

## [Sin publicar]

La versión 0.2.3 está en el árbol pero aún no tiene etiqueta.

### Añadido

- Decodificación nativa de fondos GIF/vídeo mediante las bibliotecas de FFmpeg
  (`libavformat`/`libavcodec`/`libavutil`/`libswscale`) tras el pequeño shim C en
  `crates/lugwall-wallpaper/src/media`: sondeo real del decodificador y primer
  fotograma, un demuxer nativo ISO BMFF de tablas de muestras para MP4/MOV/M4V
  (sin `libavformat`), bibliotecas FFmpeg abiertas con `dlopen` y descargadas al
  cerrarse el último decodificador, pósteres JPEG nativos y miniaturas de paleta
  de ≤160 px, hilos decodificadores marcados por tiempo por `(monitor, ruta)` con
  canal de encuentro y acuse de fotograma consumido, fotogramas BGRA con marca de
  tiempo y bucle. Las transiciones activas reciben fotogramas de medios en vivo
  sin reiniciar sus relojes; los decodificadores nativos liberan sus reservas de
  FFmpeg mientras una transición cubre la capa y reanudan si vuelve a ser
  superior, mientras las entradas de ejecución siguen registradas hasta liberarse.
  `status.player` es `"native"`; se eliminan `mpvpaper` y los procesos
  reproductores externos. Nuevos campos de `status.runtime` informan
  `playback_paths`, `playback_frames_decoded`, `playback_frames_presented`,
  `playback_frames_dropped`, `playback_errors` y contadores equivalentes.
- Crate `lugwall-cpu`: ajuste cover-fit y todo el motor de píxeles CPU de
  transiciones (todos los efectos, preparación de desenfoque, intercambio de
  fotogramas en vivo, máscara circular exacta) extraído de `lugwall-wallpaper`.
  Los tipos compartidos `Effect`/`Easing`/`Direction`/`TransitionSpec` viven una
  sola vez en `lugwall-core::render` para ambos backends CPU y GPU.
- Pruebas con fixtures GIF/MP4 reales para sondeo nativo, generación de primer
  fotograma/póster, transiciones con medios en vivo, cambios rápidos con medios
  animados, reproducción concurrente multimonitor y ciclo de vida por referencias
  del decodificador; la suite determinista A–H existente sigue en verde.
- Motor de transiciones concurrente: admisión ordenada por salida, varias
  transiciones activas e independientes en la misma salida (límite de 16 activas
  y 64 pendientes), instantáneas inmutables de origen/destino, relojes basados
  en tiempo transcurrido y ciclos explícitos `Created → Running → Completed →
  Released` (`Failed` solo por apagado, retirada de salida, fallo del renderer o
  estancamiento de 5 s). Un compositor determinista de capas opacas presenta un
  único fotograma coherente por salida e impide que transiciones antiguas
  sobrescriban destinos nuevos.
- Diagnóstico aditivo `status.runtime`: contadores de secuencia por salida,
  recuentos activos/pendientes, espacio/fondo/secuencia presentados, estado de
  la llamada de fotograma, rutas de reproducción/contadores de fotogramas,
  objetivos de render activos y diagnóstico de bytes, contadores de ciclo de
  vida y datos de progreso/identidad/intervalos por transición.
- Preparación asíncrona acotada (`PrepService`, dos trabajadores, cola de 128,
  canal de resultados acotado) con resultados etiquetados con su identidad y
  admisión pendiente presupuestada en bytes (24 MiB) fuera del hilo de pintado.
  Los fotogramas a resolución completa no se guardan entre peticiones: las
  instantáneas completadas conservan solo metadatos, las transiciones activas
  reservan fotogramas contra 96 MiB por salida y cada transición reutiliza un
  objetivo a resolución completa tras presentar.
- Ritmo por salida con llamadas de fotograma Wayland y respaldo de 50 ms, además
  de adquisición no bloqueante de ranuras SHM/DMA-BUF con reintento explícito de
  2 ms; el ciclo de medios nativos se separa de las transiciones, con sesiones
  decodificadoras vivas mientras una transición activa referencia la ruta y
  reciclado de hilos fuera del hilo de pintado.
- Pruebas deterministas obligatorias A–H (4→3→4, recorrido rápido, relojes
  independientes, preparación inversa, alternancia repetida, medios mixtos,
  aislamiento multimonitor y estrés con contrapresión) y una prueba de extremo a
  extremo de espacios rápidos con el demonio real.

- Método IPC `wallpaper.set_batch` para el conjunto de espacios de un solo
  monitor: valida de antemano el monitor, espacios únicos y todas las rutas,
  persiste todas las asignaciones con una única escritura atómica, pinta solo el
  espacio activo (una vez) y ejecuta la cadena de paleta/plantillas como máximo
  una vez cuando `wallpaper_only` es falso. Informa entradas `applied`/`skipped`
  por asignación y los espacios `rendered`, y es compatible con los clientes
  existentes.
- Retroalimentación DMA-BUF del compositor (`zwp_linux_dmabuf_v1` v4+): Lugwall
  lee los dispositivos DRM preferidos, la tabla de formatos/modificadores y las
  tranches de preferencia, empareja el dispositivo físico Vulkan mediante
  `VK_EXT_physical_device_drm`, respeta el orden de tranches al elegir un
  modificador y conserva la negociación heredada v1–v3 como respaldo.
- Publicación transaccional del tema: todas las salidas de plantillas y
  `palette.json` se renderizan, preparan en sus directorios de destino y publican
  como un lote; los fallos de renderizado, hook o publicación revierten los
  archivos ya reemplazados. Un hook fallido ahora hace fallar la etapa de tema.
- Publicación de eventos secuenciada en el hub IPC: las operaciones reservan una
  secuencia y emiten su lote por un despachador serializado, así los suscriptores
  observan valores `seq` monótonos y ordenados por lote aunque solicitudes
  concurrentes terminen en otro orden (los eventos de una operación comparten su
  secuencia).
- Cinco transiciones nuevas de fondo: `zoom`, `blur`, `wipe`, `circle` y
  `split`, junto a `slide`, `fade` y `none`.
- Una curva de suavizado independiente para las transiciones: `[wallpaper] easing`
  (`linear`, `ease-in`, `ease-out` por defecto, `ease-in-out`), sobrescribible con
  `LUGWALL_EASING` o en ejecución con `lugwall wallpaper transition --easing` y
  el campo `easing` del método IPC `wallpaper.transition`. El valor por defecto
  mantiene el `ease-out` cúbico anterior.
- Un ejemplo `hypr_lua.lua` para configuraciones de Hyprland 0.5x que usan el
  archivo Lua.
- Un ejemplo `transition_bench` en modo release que mide la preparación y el
  renderizado estable de cada efecto animado a 1080p, 1440p y 4K con fotogramas
  sintéticos. Ejecútalo con
  `cargo run --release -p lugwall-wallpaper --example transition_bench`.
- Renderizado y presentación de fondos acelerados por hardware detrás de un nuevo
  ajuste `[graphics] backend = "auto" | "cpu" | "gpu"` (sobrescribible con
  `LUGWALL_GRAPHICS_BACKEND`). El nuevo crate opcional `lugwall-gpu` usa Vulkan
  cargado dinámicamente (`ash`) para renderizar el ajuste cover-fit (Lanczos3 /
  Triangle), todos los efectos de transición, la preparación del desenfoque y
  copias de texturas, con todo el `unsafe` de Vulkan aislado detrás de tipos RAII.
- Presentación DMA-BUF mediante `zwp_linux_dmabuf_v1` con modificadores de formato
  DRM negociados (sin vuelta por CPU; una copia GPU por fotograma presentado al
  búfer exportado), ranuras con triple búfer, sincronización explícita mediante
  `linux-drm-syncobj-v1` cuando el compositor y la línea temporal DRM lo soportan,
  y sincronización DMA-BUF implícita en caso contrario. Si no hay un
  formato/modificador común, el renderizado GPU vuelve a lectura `wl_shm`; `auto`
  selecciona el backend CPU en su lugar y registra el motivo.
- Diagnóstico gráfico en `lugwall status` y en el resultado IPC `status`: un
  nuevo objeto aditivo `graphics` informa backend solicitado/seleccionado, API,
  dispositivo, método de presentación, capacidades y motivo de respaldo. El
  estado legible añade una línea `graphics:`.
- `auto` elige el renderizador CPU acotado en memoria y la presentación
  `wl_shm` porque cargar un controlador Vulkan (RADV/LLVM) mapea unas 30 MiB de
  páginas de bibliotecas compartidas antes de decodificar ninguna imagen;
  `graphics.backend = "gpu"` explícito sigue siendo la ruta Vulkan/DMA-BUF por
  hardware. Un fallo de render GPU en ejecución cambia el motor de vuelta a CPU,
  y la decodificación de imágenes y la extracción de paleta permanecen en código
  CPU compartido, así que las paletas son idénticas en ambos backends.
- Pruebas de equivalencia CPU/GPU (`gpu_correctness`, `engine_graphics`) que
  cubren escala, todos los efectos y direcciones, curvas de suavizado, manejo de
  alfa, ida y vuelta de modificadores DMA-BUF y respaldo tras pérdida simulada
  del dispositivo; además, ejemplos de benchmark en release `graphics_bench`
  (escala CPU vs GPU, transiciones, transferencias, lectura de vuelta, pintado de
  extremo a extremo, inicialización y renderizado sostenido) y `palette_bench`
  (por qué la extracción de paleta se queda en CPU).

### Cambiado

- La característica `live` (layer-shell Wayland) ya no implica `gpu` (Vulkan);
  la presentación CPU mediante `wl_shm` funciona con `--features live`. Las
  compilaciones empaquetadas usan `--features live,gpu`. Compilar desde el código
  ahora requiere `pkg-config` y bibliotecas de desarrollo de FFmpeg; los paquetes
  de Arch dependen de `ffmpeg` en ejecución y ya no listan `mpvpaper`.
- Los eventos de espacio se capturan al llegar como instantáneas inmutables con
  secuencia (id de espacio, salida, marca temporal) y se envían directamente al
  motor; una consulta tardía del espacio activo ya no puede sustituir la
  identidad del evento. La activación conserva el orden de los eventos aunque la
  preparación asíncrona termine en otro orden. El demonio separa el hilo de
  pintado de los hilos de paleta/plantillas y de sincronización de tema, y los
  cortes de reafirmación esperan a que no haya transiciones activas en la
  salida.

- **Incompatible:** el proyecto se ha renombrado de Wallflux a Lugwall. Todos los
  identificadores y rutas activos cambian con él: los crates del espacio de
  trabajo son ahora `lugwall-core`, `lugwall-cpu`, `lugwall-colors`,
  `lugwall-wallpaper`, `lugwall-gpu` y `lugwall`; el binario y la CLI son
  `lugwall`; las rutas de
  configuración, caché y ejecución usan `lugwall` (`~/.config/lugwall`,
  `~/.cache/lugwall`, `$XDG_RUNTIME_DIR/lugwall/lugwall.sock`); las variables de
  entorno usan el prefijo `LUGWALL_*`; y la unidad de usuario y los paquetes de
  Arch son `lugwall.service`, `lugwall-bin` y `lugwall-git`. Las instalaciones
  existentes deben mover sus datos y archivos a los nuevos nombres; no se
  proporcionan alias de compatibilidad.
- `lugwall daemon start`/`restart` reintentan el bloqueo de arranque durante una
  ventana acotada si el demonio anterior está terminando; `lugwall config path`
  respeta `--config`; `lugwall status` imprime el backend del fondo; el apagado
  espera hasta 6 s para unir el hilo de pintado (cubre el fence Vulkan de 5 s) y
  sella el hub de eventos tras el último aviso `stopping`.
- Los resúmenes de animación con `LUGWALL_DEBUG=1` ahora informan fotogramas
  renderizados, llamadas completadas al backend, ranuras omitidas, lateness al
  iniciar el renderizado y tiempos separados de preparación, renderizado,
  llamada al backend y reloj de animación. Las llamadas al backend son envíos,
  no prueba de presentación en el compositor.
- `[wallpaper] transition` vuelve a ser la animación de cada pintado: un `set`
  explícito, una previsualización y un cambio de espacio de trabajo. La clave
  `switch_transition` añadida en 0.2.2 se ha eliminado; `transition: "none"`
  sigue haciendo un corte.

- `lugwall-wallpaper` renderiza a través de un trait `FrameRenderer` neutral
  respecto al backend, con adaptador CPU sobre `lugwall-cpu` y adaptador GPU
  opcional sobre `lugwall-gpu`; los fotogramas de entrada se comparten sin copia
  y los medios en vivo actualizan las transiciones activas. Las compilaciones
  empaquetadas usan `live,gpu`; las compilaciones solo CPU siguen disponibles y
  cambiar `graphics.backend` exige reiniciar el demonio (`daemon.reload` conserva
  el renderizador en marcha).
- `lugwall status` imprime el backend gráfico seleccionado y el método de
  presentación; `--json` y la respuesta IPC `status` incluyen el objeto
  `graphics` completo.
- La extracción de paleta y la decodificación de imágenes estáticas se quedan
  solo en CPU y son compartidas por ambos backends gráficos.
- Lugwall distribuye ahora un único ejecutable `lugwall`. El demonio sigue
  siendo un proceso independiente en segundo plano y se ejecuta como el modo
  oculto `lugwall __daemon` lanzado por `lugwall daemon run` (alias `start`) y
  `lugwall daemon restart`; el binario separado del demonio ya no se compila ni
  se instala. La unidad de usuario ejecuta ahora
  `/usr/bin/lugwall __daemon --foreground`.

### Eliminado

- La reproducción externa con `mpvpaper` y la extracción de pósteres con un
  subproceso `ffmpeg` para fondos; ambos se sustituyen por el decodificador
  multimedia nativo de FFmpeg en `lugwall-wallpaper`.
- El ejemplo clásico `hyprland.conf`. Hyprland 0.5x usa la configuración Lua, y
  `hypr_lua.lua` lo reemplaza.

### Seguridad

- Los hooks de plantilla ya no insertan `{{ image }}`/`{{ wallpaper }}` sin
  procesar en `sh -c`: el renderizado expande esas variables mediante
  `LUGWALL_IMAGE`/`LUGWALL_WALLPAPER` con manejo consciente del contexto de
  shell (incluidos heredocs y sustituciones de comandos anidadas), y hay un
  filtro `shell_quote` disponible. La salida estándar se drena y descarta con
  captura acotada de errores, los grupos de procesos se cancelan al agotar el
  tiempo o al apagar, y los hooks con descendientes ya no bloquean el hilo de
  pintado.
- Las conexiones IPC y los suscriptores de eventos están acotados
  (`MAX_CONNECTIONS`, `MAX_SUBSCRIBERS`), las escrituras del servidor tienen
  tiempo límite y los suscriptores desconectados se liberan sin esperar a un
  evento. El socket de ejecución se crea con permisos `0600` bajo un bloqueo de
  arranque, y se rechazan rutas obsoletas que no sean sockets o sockets de otro
  usuario.
- La extracción de imágenes y vídeo aplica límites de tamaño codificado,
  píxeles decodificados y tiempo/salida de ffmpeg; las escrituras atómicas de
  estado, caché, asignaciones y plantillas usan archivos temporales exclusivos
  en lugar de nombres predecibles que pudieran ser enlaces simbólicos.

### Corregido

- La memoria del demonio de larga duración ya no crece hasta cientos de
  megabytes durante cambios normales, vistas previas 4K o reproducción de
  vídeo/GIF. Se eliminaron las cachés de fotogramas a resolución completa, las
  instantáneas completadas conservan solo metadatos, las transiciones activas
  reservan fotogramas contra 96 MiB por salida y la preparación pendiente contra
  24 MiB, y el cover-fit sigue siendo un remuestreador por filas en streaming.
  FFmpeg se abre con `dlopen` solo al usar medios, MP4/MOV/M4V evitan
  `libavformat`, la reproducción mantiene un solo fotograma BGRA vivo mediante un
  canal de encuentro marcado por tiempo y descarga las bibliotecas FFmpeg al
  cerrarse el último decodificador; los decodificadores se suspenden durante
  transiciones y antes de preparar un reemplazo saliente. El demonio limita glibc
  a una arena y fija los umbrales de mmap/trim para desmapear fotogramas
  liberados; el binario release usa LTO completa, `opt-level = "s"` y
  `panic = "abort"`. En Hyprland/RADV el demonio nuevo en `auto`/CPU con fondo
  fijo mide 6,7–7,1 MiB RSS (pico ≈22 MiB), la reproducción continua de MP4 a
  1080p 62,7–63,5 MiB RSS/pico en bucles repetidos, y la suite completa de
  estrés/cambios/medios alcanza un pico de 121 MiB (GPU explícito) / 130 MiB
  (CPU) con cero transiciones fallidas y sin tendencia a crecer.
- El respaldo GPU limpia ahora cada instantánea/fotograma GPU accesible y
  descarta el estado de presentación antes de cambiar a CPU, así que un
  dispositivo Vulkan fallido no puede quedar retenido; las caídas de textura
  liberan la contabilidad del presupuesto tras pérdida de dispositivo, las
  reservas de staging contabilizan el tamaño real asignado por el driver y la
  actualización de fotogramas animados reutiliza el estado de transición/desenfoque
  cuando solo cambia el destino.
- El backend Wayland en vivo rechaza crear nuevos grupos más allá del presupuesto
  de retención de 256 MiB para grupos retirados/cementerio, restaura una ranura
  SHM si falla la escritura, destruye grupos/búferes SHM parciales en error y
  mantiene como máximo una llamada de fotograma pendiente por salida (el ritmo de
  respaldo ya no arma llamadas nuevas).
- Cada transición iniciada renderiza ahora sus propios fotogramas de animación
  de forma independiente, incluidas las transiciones ocultas bajo una capa opaca
  más nueva. Antes solo la transición de mayor secuencia producía fotogramas,
  mientras las anteriores solo avanzaban el tiempo transcurrido y se marcaban
  completadas, omitiendo silenciosamente su trabajo de animación. Las
  transiciones ocluidas generan ahora su fotograma terminal antes de liberarse,
  las instantáneas de origen vienen del destino activado anteriormente, y
  `status.runtime` informa conteos de fotogramas renderizados, compuestos,
  ocluidos y presentados más el estado del fotograma terminal para distinguir
  esos caminos. El renderizado de círculo usa copias exactas por intervalos de
  fila (la misma máscara que el shader GPU) para que las transiciones
  concurrentes rápidas sigan respondiendo.
- El cambio de espacio usa ahora el efecto, suavizado y duración activos
  seleccionados en tiempo de ejecución (por ejemplo `circle` desde Quickshell)
  en lugar de volver a los valores por defecto del archivo de configuración
  cuando no existe una sección `[wallpaper]`.
- El cambio rápido de espacios ya no congela ni descarta transiciones, y una
  secuencia `4 → 3 → 4` (o un recorrido `1 → 2 → … → 7`) termina siempre con el
  fondo del último espacio en lugar de un destino obsoleto. Los eventos nuevos
  nunca cancelan ni reinician transiciones en marcha; un fallo de preparación
  conserva la imagen anterior y nunca asocia medios de otro espacio; los cortes
  de reafirmación no interrumpen animaciones activas; los decodificadores nativos
  GIF/vídeo siguen vivos mientras una transición los referencia, nunca los inician
  peticiones sustituidas y se detienen/reciclan al liberarse o apagar.

- Las ranuras de sincronización explícita conservan la sesión de líneas
  temporales con la que se confirmaron tras reiniciar la superficie o retirar
  ranuras GPU; las ranuras antiguas nunca se comparan con una línea temporal
  nueva cuyos puntos vuelven a empezar en 1. Un fallo al configurar la
  sincronización explícita vuelve a DMA-BUF implícito en lugar de desactivar la
  presentación GPU, y los descriptores exportados de Vulkan/DRM se validan y
  marcan `FD_CLOEXEC`.
- La creación del dispositivo Vulkan habilita `VK_KHR_image_format_list` antes
  de `VK_EXT_image_drm_format_modifier`
  (VUID-vkCreateDevice-ppEnabledExtensionNames-01387), deriva las rutas de nodo
  DRM de los valores major/minor de `VK_EXT_physical_device_drm`, limita la
  validación de shaders de Naga a capacidades Vulkan 1.1 y cachea framebuffers
  por destino para evitar asignaciones por fotograma.
- La retirada de salidas Wayland y las superficies layer cerradas mueven los
  búferes SHM/GPU en vuelo a un cementerio de conexión que se libera tras la
  liberación/el timeline; las vueltas DMA-BUF de importación tienen tiempo límite
  en lugar de bloquear el hilo de pintado.
- Publicación de tema, estado de recarga/variante y orden de eventos: un fallo de
  plantilla o hook aborta y revierte todas las salidas, la recarga restaura la
  configuración viva anterior si falla, `set_variant` propaga los errores de
  persistencia de estado, y un `wallpaper.set` en cola superado recibe un error
  explícito en lugar del informe de otra solicitud. Los lotes de eventos se
  publican en orden de secuencia.
- La presentación SHM de Wayland nunca reutiliza un búfer sin liberar (descarta
  el fotograma con contrapresión); `ensure_surface` usa un tiempo límite real
  con `poll`, las salidas se vuelven a buscar por id estable tras despachar
  eventos y las ranuras GPU/DMA-BUF se liberan solo tras la liberación del
  compositor.
- Las consultas de diseño DMA-BUF de Vulkan usan el aspecto de plano de memoria
  DRM, la pérdida del dispositivo se registra bajo el bloqueo del dispositivo,
  las dimensiones y la memoria GPU total están acotadas, y la limpieza de
  `VkFramebuffer`/staging y el rollback de sincronización explícita son
  completos en errores.
- Las transiciones ahora derivan el progreso del tiempo real transcurrido,
  omiten fotogramas atrasados cuando el renderizado se retrasa y programan el
  fotograma nuevo exacto al final de la línea temporal de `duration_ms` en
  lugar de alargar el progreso con fotogramas perdidos. `duration_ms` se
  refiere a la línea temporal de la animación, no a la finalización total ni a
  la presentación física: la preparación, el renderizado síncrono, el envío al
  backend y la planificación del sistema operativo añaden latencia.
- Un pintado sustituido durante la preparación de la transición se aborta antes
  de arrancar el reloj de la animación: ningún primer fotograma obsoleto llega
  al backend, `last_frame` conserva el fotograma mostrado anteriormente y el
  monitor queda marcado como incompleto para el siguiente repintado.
- Un pintado en una salida ya no cancela una transición en curso en otra
  salida; la cancelación de pintados se sigue por monitor.
- Un cambio de espacio de trabajo ya no desliza el fondo por segunda vez cuando
  la paleta se regenera después del cambio. Los clientes deben refrescar los
  colores con `lugwall palette generate` en lugar de llamar otra vez a
  `lugwall set`.
- `lugwall palette generate` respeta un override persistido con
  `lugwall theme set`, así que regenerar una paleta no puede cambiar la variante
  clara/oscura que se le indicó al demonio.
- `lugwall daemon run` vuelve después de que terminen la paleta y el pintado
  iniciales (con un límite de 10 segundos), así que un cliente que arranca con el
  demonio no puede pintar un respaldo antes del primer pintado del demonio.
- `--debug` ahora traza `set`, `preview` y `preview-clear`, así que un pintado que
  viene de un cliente es visible en el registro.

### Empaquetado

- La unidad de usuario systemd ya no borra el socket vivo en `ExecStartPre`; la
  limpieza de sockets obsoletos permanece dentro del bloqueo de arranque del
  demonio.
- Las GitHub Actions fijan SHAs completos de commit (y el contenedor de
  compilación Arch un digest), el despliegue de docs se limita a empujes a
  `master`, los checkouts desactivan la persistencia de credenciales y la CI
  ejecuta `spirv-val --target-env vulkan1.1` sobre el shader generado.
- El archivo de bloqueo actualiza `serde`, `serde_core` y `serde_derive` de
  1.0.229 (yanked) a 1.0.230.
- Las sumas de comprobación de `lugwall-bin` vuelven a `SKIP` para un árbol sin
  publicar, y el trabajo de recursos de publicación nombra ese error en lugar de
  fallar por una descarga ausente.
- Los paquetes de Arch listan `vulkan-icd-loader`, `vulkan-radeon`,
  `vulkan-intel`, `vulkan-nouveau` y `nvidia-utils` como dependencias
  opcionales para la aceleración GPU (el respaldo CPU funciona sin ellas);
  `packaging/config.toml.example` documenta `[graphics]`.
- Los paquetes, recursos de publicación, CI y la unidad de usuario instalan solo
  `/usr/bin/lugwall`; el ejecutable separado obsoleto desaparece.
- El sitio de documentación de versiones vive ahora en `web/` y lo compila y
  despliega el flujo de trabajo Docs; `docs/` contiene documentación del código
  fuente para colaboradores y el empaquetado instala las fuentes de
  documentación de versiones desde `web/src/content/docs/`.

## [0.2.2] - 2026-12-10

### Añadido

- `[wallpaper] switch_transition` (y `LUGWALL_SWITCH_TRANSITION`) para animar los
  repintados por eventos de espacio de trabajo por separado de un `set`
  explícito. Esta opción se eliminó de nuevo en 0.2.3; `transition` impulsa cada
  pintado.

### Corregido

- La CI instala el paquete real cuando `makepkg` también genera un paquete de
  depuración separado.

## [0.2.1] - 2026-12-10

### Corregido

- Un cambio de espacio de trabajo ya no repite la transición de deslizamiento
  configurada después de que el compositor haya movido el espacio. Los repintados
  por eventos cortan; un `set` explícito conserva la transición configurada. Una
  prueba de regresión cuenta fotogramas del backend: uno para un cambio, muchos
  para un `set`.
- `lugwall-git` produce una versión usable en un clon sin etiquetas o superficial
  recurriendo al número de commits en lugar de a un `git describe` vacío.

### Cambiado

- El trabajo de recursos de publicación compara los árboles de origen entre la
  etiqueta y el commit probado en lugar de exigir que la etiqueta apunte a ese
  commit exacto.

## [0.2.0] - 2026-12-10

Esta versión reestructuró el proyecto en torno a dos motores e hizo de la CLI la
única interfaz de usuario. Cambia la configuración, el empaquetado y la superficie
IPC.

### Cambiado

- **Incompatible:** el espacio de trabajo pasa de ocho crates a cuatro:
  `lugwall-core`, los motores independientes `lugwall-wallpaper` y
  `lugwall-colors`, y la capa de aplicación `lugwall`.
- **Incompatible:** el crate de aplicación de temas de escritorio y sus
  integraciones desaparecen. Lugwall ya no aplica temas por sí mismo: una
  entrada `[templates.<name>]` declara el archivo a renderizar y dónde escribirlo.
- **Incompatible:** se eliminaron los RPC `palette.get`, `palette.render`,
  `theme.apply`, `template.list` y `config.get`. La generación de paletas, la
  exportación JSON, el renderizado de plantillas y la lectura de configuración son
  comandos locales de la CLI.
- **Incompatible:** se eliminaron `[daemon] autostart_theme` y `[palette] mode`.
  `[theme] variant_mode` es la única decisión claro/oscuro.
- **Incompatible:** el empaquetado AUR se dividió en `lugwall-bin` (recurso de
  versión precompilado) y `lugwall-git` (compila `master`). Ambos proporcionan y
  entran en conflicto con `lugwall`.
- El demonio solo aceptaba opciones mientras `lugwall` era dueño del ciclo de
  vida (`daemon run`, `daemon restart`, `daemon status`, `daemon stop`). Desde el
  cambio sin publicar del ejecutable único, el demonio se ejecuta como el modo
  oculto `lugwall __daemon`.

### Añadido

- Extracción de paletas de imágenes, GIF y primeros fotogramas de vídeo, la
  exportación/importación JSON de paleta y una caché de paletas direccionada por
  contenido.
- El catálogo de plantillas con precedencia usuario/sistema, siembra, restauración,
  errores por entrada, hooks y una prueba que renderiza cada plantilla incluida.
- 17 ejemplos de plantillas por defecto instalados en
  `/usr/share/lugwall/templates/`.
- Una pasada de arranque del demonio que prepara y pinta el espacio visible, para
  que un reinicio ya no deje el fondo en blanco, además de un bloqueo de
  publicación para que el trabajador, el arranque y `theme set` no se intercalen.
- `packaging/release.sh` compila y verifica el recurso de publicación, actualiza la
  suma de comprobación de `lugwall-bin` y ambos archivos `.SRCINFO`, y admite un
  modo `--dev` para la CI.

## [0.1.0] - 2026-12-09

### Añadido

- Versión inicial: asignaciones de fondos con reproducción animada, un backend
  layer-shell, generación y caché de paletas, renderizado y aplicación de temas, un
  demonio JSON-RPC, una CLI, eventos y un paquete Arch.
- Documentación de arquitectura, configuración, IPC, mapeo de paleta,
  integraciones y limitaciones conocidas.

[Sin publicar]: https://github.com/Ramon-Ariel-ET12/Lugwall/compare/v0.2.2...master
[0.2.2]: https://github.com/Ramon-Ariel-ET12/Lugwall/compare/v0.2.1...v0.2.2
[0.2.1]: https://github.com/Ramon-Ariel-ET12/Lugwall/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/Ramon-Ariel-ET12/Lugwall/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/Ramon-Ariel-ET12/Lugwall/releases/tag/v0.1.0
