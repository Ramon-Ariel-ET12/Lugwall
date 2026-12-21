---
title: Limitaciones
description: "Fronteras actuales: compatibilidad con compositores, herramientas opcionales, una paleta a la vez y alcance de la verificación."
---

Lo que Lugwall no afirma y dónde se detuvo la verificación. Nada de esto es un
plan; es la frontera actual.

## Compositor y reproducción

- **Los píxeles en vivo necesitan Hyprland (o un compositor wlroots con
  `zwlr_layer_shell_v1`).** La característica `live` está activada en la
  compilación empaquetada. Sin ella (o sin compositor) el demonio funciona en modo
  degradado: las asignaciones, las paletas, la exportación JSON y las plantillas
  funcionan, pero nada llega a la pantalla. `lugwall status` informa `degraded` y
  el backend del fondo.
- **El seguimiento de espacios de trabajo es específico de Hyprland.** El
  observador lee
  `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket2.sock` y procesa
  eventos `focusedmon`/`workspace`/`moveworkspace`/`monitor*`/`createworkspace`.
  En otro compositor, asigna por monitor/espacio explícitamente (`lugwall set`) y
  se mantendrán aplicados; solo se pierde el cambio automático.
- **Los fondos animados se decodifican nativamente, solo vídeo.** Los fondos GIF
  y de vídeo los decodifica Lugwall con las bibliotecas de FFmpeg dentro del
  demonio; no se lanza `mpvpaper` ni otro proceso reproductor externo, y el
  paquete `ffmpeg` del sistema aporta las bibliotecas compartidas (cargadas al
  primer uso multimedia y descargadas al pararse el último decodificador). Los
  archivos MP4/MOV/M4V se demuxean con el analizador nativo de tablas de muestras
  de Lugwall; otros contenedores cargan `libavformat` como respaldo. El audio no
  se reproduce; la pista de vídeo se repite en bucle. Un fallo del decodificador
  mantiene el último fotograma válido e incrementa
  `runtime.outputs.<monitor>.playback_errors` sin detener los relojes de
  transición.
- **El muestreo directo de vídeo para paletas sigue usando `ffmpeg`.** Las cadenas
  de paleta/tema del demonio muestrean el póster decodificado nativamente, pero
  `lugwall palette generate` sobre un archivo de vídeo ejecuta el `ffmpeg`
  opcional (límite de 15 s) para extraer su primer fotograma; los GIF e imágenes se
  decodifican con el crate `image`.

## Aceleración por hardware

- **El renderizado GPU es explícito y necesita un cargador de Vulkan y un
  controlador de hardware.** La compilación empaquetada incluye la característica
  `gpu` junto con `live`, pero `auto` y `cpu` usan el renderizador CPU ligero
  (`wl_shm`). Cargar un controlador Vulkan (RADV/LLVM) cuesta unas 30 MiB de
  páginas compartidas antes de decodificar ninguna imagen, lo que supera el
  presupuesto de memoria estática. Los rasterizadores por software
  (`llvmpipe`/`lavapipe`) se rechazan; si faltan controlador, dispositivo o
  cargador de Vulkan, `graphics.backend = "gpu"` explícito falla el arranque con
  un error claro. El modo GPU explícito también supera el presupuesto animado de
  <70 MiB por las bibliotecas compartidas del controlador; `auto` es el valor por
  defecto acotado en memoria.
- **La presentación DMA-BUF depende del soporte del compositor.** La ruta GPU
  negocia la retroalimentación DMA-BUF v4+ por defecto de `zwp_linux_dmabuf_v1`
  (dispositivo DRM preferido y pares formato/modificador ordenados por tranches)
  o eventos heredados v1–v3; un compositor sin el protocolo o sin un modificador
  común recibe una lectura de vuelta `wl_shm` con `gpu` explícito (más lento);
  `auto` se queda en el backend CPU. La sincronización explícita requiere
  `linux-drm-syncobj-v1`, soporte de timeline syncobj DRM y una GPU Vulkan con
  `VK_EXT_physical_device_drm`; en caso contrario (o si falla la configuración
  explícita) se usa la sincronización DMA-BUF implícita con `wl_buffer.release`.
- **La decodificación y la extracción de paleta son solo CPU.** El backend GPU
  acelera el ajuste cover-fit, el renderizado de transiciones, la preparación del
  desenfoque y la presentación DMA-BUF; la decodificación PNG/JPEG/GIF y la
  extracción de paleta son código CPU compartido, así que las paletas son
  idénticas en ambos backends. La paleta muestrea una miniatura de 160 px donde
  una transferencia a GPU costaría más que `pick_source()`.
- **`graphics.backend` se elige al arrancar el demonio.** `daemon.reload`
  actualiza fondos, paleta y plantillas pero conserva el renderizador en marcha;
  reinicia el demonio tras cambiar el backend. Un fallo de render GPU en
  ejecución pasa al renderizador CPU hasta reiniciar; un fallo de presentación
  DMA-BUF desactiva DMA-BUF en esa salida (se queda en lectura `wl_shm`).
- **Hardware verificado frente a teórico.** La presentación GPU en vivo, todos los
  efectos de transición y la sincronización explícita se verificaron en Hyprland
  0.57.2 con una iGPU AMD Radeon Vega (RADV RENOIR, Mesa 26.3.2, Vulkan 1.4.363,
  con retroalimentación `linux-dmabuf` v4 y `linux-drm-syncobj` anunciados), y las
  pruebas GPU se ejecutaron con `VK_LAYER_KHRONOS_validation` y validación de
  sincronización activadas. Otros controladores Vulkan de Mesa o del fabricante,
  el emparejamiento de dispositivos híbridos/multi-GPU y compositores wlroots
  están soportados por las mismas rutas negociadas pero no se ejercieron
  manualmente aquí; las pruebas de corrección GPU se ejecutan contra el hardware
  local y se omiten si no hay GPU física (la CI no tiene cabecera gráfica).

## Color y temas

- **La paleta es una construcción propia de estilo Material de Lugwall**, no una
  reproducción byte a byte de Material You ni de otra herramienta. Los roles,
  rangos y el mapeo base16 están documentados en [Mapeo de paleta](../../guides/palette/).
- **Lugwall escribe archivos; no recarga aplicaciones.** Un `post_hook` es la
  forma de decirle a una barra, terminal o compositor que vuelva a leer sus
  colores. Qué archivo lee un programa y si necesita una señal de recarga depende
  de la entrada que escribas.
- **No se generan temas de iconos ni de cursores.** Un tema de cursor o iconos es
  arte, no una paleta; los ejemplos `cursor.theme`/`index.theme` incluidos solo
  registran los colores de la paleta como metadatos.
- **No se escribe la preferencia claro/oscuro del sistema.** Lugwall usaba
  `gsettings`; esa integración desapareció con el resto del código específico de
  escritorio. Escribe la preferencia tú mismo con una plantilla, o deja que las
  herramientas de la sesión lo hagan (el override de `theme set` solo decide qué
  asignación publica Lugwall).

## Concurrencia y múltiples escritores

- **Dentro del demonio se publica una paleta a la vez.** El trabajador, la pasada
  de arranque, la cola de tema que agrupa avisos y `theme set` se serializan en
  un bloqueo de publicación, así que `palette.json`, los archivos renderizados y
  la paleta en memoria del demonio no pueden describir fondos distintos.
- **La paleta global sigue al monitor enfocado.** Varios monitores pueden mostrar
  fondos distintos, pero `palette.json` y las plantillas describen el fondo activo
  del monitor enfocado. Los commits de salidas no enfocadas se ignoran para la
  publicación de paleta; mover el foco encola el objetivo actual de esa salida.
  Los avisos de tema se agrupan al último y una generación obsoleta de paleta se
  omite antes de publicar.
- **La CLI puede escribir mientras el demonio se ejecuta.** `lugwall palette
  generate` ahora publica `palette.json` y las plantillas como una sola
  transacción, y `lugwall template render` escribe las salidas de plantillas desde
  el proceso de quien llama; el bloqueo del demonio no cubre un segundo proceso.
  Los dos aún pueden sobrescribirse con la paleta del último escritor (y ejecutar
  un hook dos veces). Usa uno u otro cuando haya una cadena en curso.
- **Un hook lento retrasa la siguiente cadena.** La publicación está serializada,
  así que un `post_hook` que llega a su límite de 10 s también retrasa un
  `wallpaper.set`/`theme.set` concurrente; el tiempo de espera de respuesta de 60 s
  de la CLI es el punto en el que informa un error de transporte aunque el demonio
  siga trabajando.
- **El apagado detiene primero el hilo de pintado.** Un `daemon.quit`/SIGTERM
  activa una señal de parada, cancela los hooks y ayudantes activos, espera hasta
  6 s a un pintado en curso (el tiempo de espera del fence Vulkan es 5 s) y
  después detiene los decodificadores de reproducción nativos y recicla sus
  hilos; un pintado bloqueado se omite. El socket se enlaza antes del primer
  pintado, pero `lugwall daemon run` publica la disponibilidad solo después de que
  terminen la paleta y el pintado iniciales (con un límite de 10 s); una cadena más
  lenta continúa en segundo plano.

## Verificado

- La suite completa (`cargo test --workspace --all-features`) es hermética: raíces
  HOME/XDG temporales, un `PATH` de prueba y un socket de compositor falso. Cubre
  extracción, paletas, la ida y vuelta del JSON, renderizado y errores de
  plantillas, hooks y tiempos de espera, la precedencia de búsqueda (`explicit` →
  `user` → `system`), siembra, restauración, la cadena del demonio, reinicios, el
  override de variante, la atribución de espacios de trabajo y los comandos
  locales de la CLI.
- Cada plantilla incluida se renderiza en CI contra una paleta real
  (`crates/lugwall-colors/tests/shipped_templates.rs`), así que una errata en el
  conjunto por defecto no puede publicarse.
- La equivalencia CPU/GPU está cubierta por pruebas condicionadas al hardware:
  `gpu_correctness` comprueba escala (ampliación Lanczos3, reducción Triangle,
  recorte, tamaños impares y un caso 1080p), todos los efectos y direcciones,
  curvas de suavizado, manejo de alfa, extremos exactos y máscaras de círculo
  exactas en varios tamaños/progresos; las pruebas de `lugwall-gpu` (`src/vk/tests.rs`) cubren ida y
  vuelta de modificadores DMA-BUF, entradas inválidas, texturas de otro
  dispositivo/alias, lectura concurrente, errores de pérdida de dispositivo y
  ciclo de vida de recursos; las pruebas del módulo `live/` cubren el conteo
  de ranuras implícitas/explícitas; `engine_graphics` cubre pintado GPU sin
  cabecera, CPU multi-monitor y vuelta a CPU tras fallos GPU simulados (cover-fit
  y transición). Las tolerancias son como máximo un nivel de 8 bits de diferencia
  en remuestreo/efectos de coma flotante (MAE < 0,5 escala, < 0,05 transiciones).
  El hardware se omite si falta, así que la CI sin cabecera no afirma validación
  GPU.
- El comportamiento en vivo del backend layer-shell (píxeles reales) no puede
  cubrirse con la suite hermética: necesita un compositor en ejecución. Se
  verificó manualmente en Hyprland 0.57.2 / AMD RADV: pintado CPU por `wl_shm`,
  transiciones, cambio por espacio de trabajo, reproducción nativa de vídeo
  durante transiciones, y la ruta GPU DMA-BUF con sincronización explícita
  (`examples/live_gpu_smoke.rs`, que afirma el modo de presentación
  seleccionado, y el bloque `graphics` del estado del demonio).
