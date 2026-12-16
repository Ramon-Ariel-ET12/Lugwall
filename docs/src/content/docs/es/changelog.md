---
title: Registro de cambios
description: Historial de versiones de Wallflux, de la más reciente a la más antigua.
tableOfContents:
  minHeadingLevel: 2
  maxHeadingLevel: 2
---

Todos los cambios notables de Wallflux se registran aquí. El formato sigue
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) y el proyecto usa
[Versionado semántico](https://semver.org/spec/v2.0.0.html).

## [Sin publicar]

La versión 0.2.3 está en el árbol pero aún no tiene etiqueta.

### Añadido

- Cinco transiciones nuevas de fondo: `zoom`, `blur`, `wipe`, `circle` y
  `split`, junto a `slide`, `fade` y `none`.
- Una curva de suavizado independiente para las transiciones: `[wallpaper] easing`
  (`linear`, `ease-in`, `ease-out` por defecto, `ease-in-out`), sobrescribible con
  `WALLFLUX_EASING` o en ejecución con `wallflux wallpaper transition --easing` y
  el campo `easing` del método IPC `wallpaper.transition`. El valor por defecto
  mantiene el `ease-out` cúbico anterior.
- Un ejemplo `hypr_lua.lua` para configuraciones de Hyprland 0.5x que usan el
  archivo Lua.
- Un ejemplo `transition_bench` en modo release que mide la preparación y el
  renderizado estable de cada efecto animado a 1080p, 1440p y 4K con fotogramas
  sintéticos. Ejecútalo con
  `cargo run --release -p wallflux-wallpaper --example transition_bench`.
- Renderizado y presentación de fondos acelerados por hardware detrás de un nuevo
  ajuste `[graphics] backend = "auto" | "cpu" | "gpu"` (sobrescribible con
  `WALLFLUX_GRAPHICS_BACKEND`). El nuevo crate opcional `wallflux-gpu` usa Vulkan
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
- Diagnóstico gráfico en `wallflux status` y en el resultado IPC `status`: un
  nuevo objeto aditivo `graphics` informa backend solicitado/seleccionado, API,
  dispositivo, método de presentación, capacidades y motivo de respaldo. El
  estado legible añade una línea `graphics:`.
- El respaldo CPU sigue siendo la implementación de referencia: `auto` usa GPU
  solo cuando la presentación DMA-BUF está disponible, un fallo de render GPU en
  ejecución cambia el motor de vuelta a CPU, y la decodificación de imágenes y la
  extracción de paleta permanecen en código CPU compartido, así que las paletas
  son idénticas en ambos backends.
- Pruebas de equivalencia CPU/GPU (`gpu_correctness`, `engine_graphics`) que
  cubren escala, todos los efectos y direcciones, curvas de suavizado, manejo de
  alfa, ida y vuelta de modificadores DMA-BUF y respaldo tras pérdida simulada
  del dispositivo; además, ejemplos de benchmark en release `graphics_bench`
  (escala CPU vs GPU, transiciones, transferencias, lectura de vuelta, pintado de
  extremo a extremo, inicialización y renderizado sostenido) y `palette_bench`
  (por qué la extracción de paleta se queda en CPU).

### Cambiado

- Los resúmenes de animación con `WALLFLUX_DEBUG=1` ahora informan fotogramas
  renderizados, llamadas completadas al backend, ranuras omitidas, lateness al
  iniciar el renderizado y tiempos separados de preparación, renderizado,
  llamada al backend y reloj de animación. Las llamadas al backend son envíos,
  no prueba de presentación en el compositor.
- `[wallpaper] transition` vuelve a ser la animación de cada pintado: un `set`
  explícito, una previsualización y un cambio de espacio de trabajo. La clave
  `switch_transition` añadida en 0.2.2 se ha eliminado; `transition: "none"`
  sigue haciendo un corte.

- `wallflux-wallpaper` renderiza ahora a través de un trait `FrameRenderer`
  neutral respecto al backend (referencia CPU y adaptador GPU) y comparte los
  fotogramas de entrada de las transiciones sin copia. La característica
  empaquetada `live` activa el soporte GPU; las compilaciones solo CPU siguen
  disponibles y cambiar `graphics.backend` exige reiniciar el demonio
  (`daemon.reload` conserva el renderizador en marcha).
- `wallflux status` imprime el backend gráfico seleccionado y el método de
  presentación; `--json` y la respuesta IPC `status` incluyen el objeto
  `graphics` completo.
- La extracción de paleta y la decodificación de imágenes estáticas se quedan
  solo en CPU y son compartidas por ambos backends gráficos.
- Wallflux distribuye ahora un único ejecutable `wallflux`. El demonio sigue
  siendo un proceso independiente en segundo plano y se ejecuta como el modo
  oculto `wallflux __daemon` lanzado por `wallflux daemon run` (alias `start`) y
  `wallflux daemon restart`; el binario separado `wallfluxd` ya no se compila ni
  se instala. La unidad de usuario ejecuta ahora
  `/usr/bin/wallflux __daemon --foreground`.

### Eliminado

- El ejemplo clásico `hyprland.conf`. Hyprland 0.5x usa la configuración Lua, y
  `hypr_lua.lua` lo reemplaza.

### Seguridad

- Los hooks de plantilla ya no interpolan literalmente `{{ image }}`/`{{ wallpaper }}`
  en `sh -c`: el renderizado de hooks entrecomilla para la shell la ruta según el
  contexto de entrecomillado que la rodea, y hay un filtro `shell_quote`
  disponible para entrecomillado explícito. La salida estándar de los hooks se
  drena y descarta con captura acotada de errores, y los hooks que dejan
  descendientes ya no bloquean el hilo de pintado.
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
  colores con `wallflux palette generate` en lugar de llamar otra vez a
  `wallflux set`.
- `wallflux palette generate` respeta un override persistido con
  `wallflux theme set`, así que regenerar una paleta no puede cambiar la variante
  clara/oscura que se le indicó al demonio.
- `wallflux daemon run` vuelve después de que terminen la paleta y el pintado
  iniciales (con un límite de 10 segundos), así que un cliente que arranca con el
  demonio no puede pintar un respaldo antes del primer pintado del demonio.
- `--debug` ahora traza `set`, `preview` y `preview-clear`, así que un pintado que
  viene de un cliente es visible en el registro.

### Empaquetado

- Las sumas de comprobación de `wallflux-bin` vuelven a `SKIP` para un árbol sin
  publicar, y el trabajo de recursos de publicación nombra ese error en lugar de
  fallar por una descarga ausente.
- Los paquetes de Arch listan `vulkan-icd-loader`, `vulkan-radeon`,
  `vulkan-intel`, `vulkan-nouveau` y `nvidia-utils` como dependencias
  opcionales para la aceleración GPU (el respaldo CPU funciona sin ellas);
  `packaging/config.toml.example` documenta `[graphics]`.
- Los paquetes, recursos de publicación, CI y la unidad de usuario instalan solo
  `/usr/bin/wallflux`; el ejecutable obsoleto `/usr/bin/wallfluxd` desaparece.

## [0.2.2] - 2026-12-10

### Añadido

- `[wallpaper] switch_transition` (y `WALLFLUX_SWITCH_TRANSITION`) para animar los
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
- `wallflux-git` produce una versión usable en un clon sin etiquetas o superficial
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
  `wallflux-core`, los motores independientes `wallflux-wallpaper` y
  `wallflux-colors`, y la capa de aplicación `wallflux`.
- **Incompatible:** `wf_theme` y sus integraciones de escritorio desaparecen.
  Wallflux ya no aplica temas por sí mismo: una entrada `[templates.<name>]`
  declara el archivo a renderizar y dónde escribirlo.
- **Incompatible:** se eliminaron los RPC `palette.get`, `palette.render`,
  `theme.apply`, `template.list` y `config.get`. La generación de paletas, la
  exportación JSON, el renderizado de plantillas y la lectura de configuración son
  comandos locales de la CLI.
- **Incompatible:** se eliminaron `[daemon] autostart_theme` y `[palette] mode`.
  `[theme] variant_mode` es la única decisión claro/oscuro.
- **Incompatible:** el empaquetado AUR se dividió en `wallflux-bin` (recurso de
  versión precompilado) y `wallflux-git` (compila `master`). Ambos proporcionan y
  entran en conflicto con `wallflux`.
- El demonio solo aceptaba opciones mientras `wallflux` era dueño del ciclo de
  vida (`daemon run`, `daemon restart`, `daemon status`, `daemon stop`). Desde el
  cambio sin publicar del ejecutable único, el demonio se ejecuta como el modo
  oculto `wallflux __daemon`.

### Añadido

- Extracción de paletas de imágenes, GIF y primeros fotogramas de vídeo, la
  exportación/importación JSON de paleta y una caché de paletas direccionada por
  contenido.
- El catálogo de plantillas con precedencia usuario/sistema, siembra, restauración,
  errores por entrada, hooks y una prueba que renderiza cada plantilla incluida.
- 17 ejemplos de plantillas por defecto instalados en
  `/usr/share/wallflux/templates/`.
- Una pasada de arranque del demonio que prepara y pinta el espacio visible, para
  que un reinicio ya no deje el fondo en blanco, además de un bloqueo de
  publicación para que el trabajador, el arranque y `theme set` no se intercalen.
- `packaging/release.sh` compila y verifica el recurso de publicación, actualiza la
  suma de comprobación de `wallflux-bin` y ambos archivos `.SRCINFO`, y admite un
  modo `--dev` para la CI.

## [0.1.0] - 2026-12-09

### Añadido

- Versión inicial: asignaciones de fondos con reproducción animada, un backend
  layer-shell, generación y caché de paletas, renderizado y aplicación de temas, un
  demonio JSON-RPC, una CLI, eventos y un paquete Arch.
- Documentación de arquitectura, configuración, IPC, mapeo de paleta,
  integraciones y limitaciones conocidas.

[Sin publicar]: https://github.com/Ramon-Ariel-ET12/Wallflux/compare/v0.2.2...master
[0.2.2]: https://github.com/Ramon-Ariel-ET12/Wallflux/compare/v0.2.1...v0.2.2
[0.2.1]: https://github.com/Ramon-Ariel-ET12/Wallflux/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/Ramon-Ariel-ET12/Wallflux/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/Ramon-Ariel-ET12/Wallflux/releases/tag/v0.1.0
