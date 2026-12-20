---
title: Decisiones de diseño
description: Las restricciones que dieron forma a los límites de crates, los formatos de datos y el comportamiento del demonio.
---

Estas son las decisiones que explican la forma del código. Cada una indica el
motivo y la consecuencia que notarás al usar o cambiar Lugwall.

## Dos motores que no se conocen

**Decisión.** `lugwall-wallpaper` y `lugwall-colors` dependen solo de
`lugwall-core`. La capa de aplicación `lugwall` es el único crate que enlaza
ambos.

**Por qué.** El motor de color no tiene conocimiento del escritorio: extrae una
paleta y renderiza archivos de texto. El motor de fondos no tiene conocimiento de
paletas. Mantener fuera esa arista permite que los comandos locales usen colores
sin demonio ni compositor, y evita que un fallo de presentación deforme el modelo
de color.

**Consecuencia.** Una función que abarca ambos motores (la cadena fondo → paleta →
plantillas) pertenece a `lugwall`, no a ninguno de los motores.

## Los archivos se declaran, nunca se suponen

**Decisión.** No hay destinos de tema integrados. Un archivo se renderiza solo
porque existe una entrada `[templates.<name>]`, y la entrada nombra tanto el origen
como el destino.

**Por qué.** Lugwall sabe renderizar texto para una paleta; no sabe qué hoja de
estilos lee una barra, una terminal o un compositor, ni si ese programa necesita
una señal de recarga. Una tabla compilada de salidas GTK/KDE/Qt codificaría el
diseño de otra aplicación y quedaría obsoleta.

**Consecuencia.** Una configuración vacía no escribe nada. `post_hook` es la forma
de decirle a un programa que vuelva a leer sus colores, y quien escribe la entrada
lo decide.

## Los errores de plantilla son visibles

**Decisión.** Las plantillas usan MiniJinja con valores indefinidos estrictos. Una
variable desconocida hace fallar la entrada con
`template '<name>': undefined value`. El renderizador de archivos y el de cadenas
(`lugwall palette render`) comparten el mismo entorno.

**Por qué.** Una cadena vacía silenciosa produce un tema que parece roto sin
ningún error. Una errata debe fallar antes de sobrescribir un archivo que funciona.

**Consecuencia.** La publicación del tema es transaccional: todas las entradas
y `palette.json` se renderizan y preparan primero, y un fallo de análisis,
renderizado, hook o publicación aborta el lote y revierte los archivos ya
reemplazados.

## `palette.json` es el contrato

**Decisión.** El documento de paleta exportado es exactamente el contexto de las
plantillas. `Palette::from_json` lo lee de vuelta, así que las plantillas se pueden
regenerar sin volver a leer la imagen.

**Por qué.** Un único documento serializado hace que la extracción de paleta, el
renderizado de plantillas y el demonio coincidan en qué significa «la paleta
actual». Se puede inspeccionar, copiar o editar.

**Consecuencia.** Los cambios en el documento son cambios de API visibles para el
usuario: los nombres de rol, las ranuras base16 y sus representaciones deben estar
documentados en [Mapeo de paleta](../../guides/palette/) y probados con ida y
vuelta.

## La CLI es dueña del demonio

**Decisión.** `lugwall` es la superficie de comandos, incluidos
`daemon run|restart|status|stop`, y es el único ejecutable. El demonio se ejecuta
como el mismo ejecutable en un modo oculto `lugwall __daemon` que solo acepta
opciones de transporte y nunca un comando público.

**Por qué.** Una sola interfaz evita dos implementaciones del mismo verbo. Un solo
ejecutable también elimina un segundo binario que compilar, instalar y mantener
sincronizado, mientras que el modo oculto sigue haciendo identificable el proceso
de larga duración en `ps`, `pgrep`, systemd y los registros.

**Consecuencia.** `lugwall daemon run` (alias `start`) lanza el ejecutable actual
`lugwall` con `__daemon --foreground` y una tubería de disponibilidad, y termina
con el resultado real de arranque del hijo. La disponibilidad se publica después
de la paleta y el pintado iniciales, con un límite de 10 segundos, así que un
cliente puede arrancar de inmediato sin repintar sobre el demonio. La unidad de
usuario ejecuta `/usr/bin/lugwall __daemon --foreground` directamente para que
systemd supervise el proceso demonio. Ejecuta uno u otro, no ambos.

## Las superficies se quedan en su hilo creador

**Decisión.** El demonio es dueño de una superficie layer-shell por salida,
creada y pintada en el mismo hilo. Cada pintado se encola a ese hilo.

**Por qué.** Pintar una superficie Wayland desde otro hilo no llega a la pantalla.
Por eso el observador de espacios de trabajo y el trabajador del flujo solo envían
señales; nunca pintan directamente.

**Consecuencia.** El apagado cancela los ayudantes activos y espera hasta 6
segundos al hilo de pintado (cubre el fence Vulkan de 5 s), después detiene los
decodificadores de reproducción nativos y sella el hub de eventos con el último
aviso `stopping`.

## Espacios secuenciales, transiciones concurrentes

**Decisión.** Cada evento de espacio se captura al llegar como una instantánea
inmutable con secuencia monótona, salida, id de espacio capturado e identidad de
preparación. Por salida, la activación sigue el orden de secuencia de los eventos
incluso si la preparación asíncrona termina en otro orden. Una vez admitida,
cada transición tiene instantáneas inmutables de origen/destino, su propio reloj
de tiempo transcurrido y un ciclo explícito `Created → Running → Completed →
Released`. Un evento nuevo nunca cancela, reinicia ni sobrescribe una transición
activa; hasta 16 transiciones pueden ejecutarse a la vez en una salida, sujetas
al presupuesto de bytes de fotogramas activos (128 MiB; cinco simultáneas a
1080p, una a 4K), con hasta 64 peticiones pendientes ordenadas y un presupuesto
de medios preparados de 64 MiB.

**Por qué.** Los fallos reportados venían de acoplar el estado de animación a la
petición de espacio más reciente: cambios rápidos se cancelaban entre sí, un hilo
de pintado bloqueado serializaba trabajo ajeno y una consulta tardía del espacio
activo podía sustituir la identidad de una ráfaga `4 → 3 → 4`. La admisión
ordenada y ciclos independientes mantienen correcto el orden lógico mientras las
animaciones se solapan. Los fallos de preparación conservan su identidad original
y nunca pintan medios de otro espacio.

**Consecuencia.** Toda transición iniciada alcanza un estado terminal. Varias
animaciones avanzan cada tick sin esperarse; un conjunto activo lleno o un
presupuesto de bytes agotado encola peticiones preparadas en orden y el exceso de
pendientes es un error explícito y contado de sobrecarga, no una cola sin límite.
La preparación usa un grupo de trabajadores acotado; sondear, decodificar el
primer fotograma y generar pósteres nativos nunca corre en el hilo de pintado, y
los trabajos de preparación pendientes se programan dentro del presupuesto de
medios. El demonio tiene un hilo de pintado
dedicado y otro de sincronización de tema, y el observador envía eventos directo
al motor. Las reafirmaciones de corte se difieren hasta que la salida no tiene
animaciones activas.

## Un compositor de salida con capas opacas inmutables

**Decisión.** Un monitor tiene una superficie física de presentación y un solo
compositor. Cada transición posee estado de render privado e instantáneas
inmutables `Arc<Frame>` de origen y destino. Las capas se ordenan por secuencia;
como todos los efectos actuales producen fotogramas opacos de pantalla completa,
la capa de mayor secuencia es el fotograma compuesto visible y se presenta un
único fotograma coherente por salida por llamada de fotograma disponible. Una
transición nueva captura la instantánea inmutable del destino de la transición
activada anteriormente (o de la imagen sembrada) como su origen.
`completed_top` guarda el destino completado más reciente, de modo que una
finalización antigua tardía no sobrescribe un fondo final más nuevo. Cada
transición pendiente renderiza sus propios fotogramas de forma independiente en
un objetivo privado, incluidas las capas ocluidas; el fotograma de mayor
secuencia se selecciona para la composición, los fotogramas ocluidos se cuentan
por separado y cada transición genera su fotograma terminal antes de liberarse.

**Por qué.** Que muchas transiciones enviaran fotogramas completos a la misma
superficie competiría por búferes y dejaría ganar un final antiguo. La
composición opaca por capa superior es determinista, evita pases de mezcla
múltiples por tick para los efectos actuales y conserva continuidad visual con la
instantánea de origen. Los fotogramas con conteo de referencias y un objetivo
privado por transición mantienen vivos CPU/GPU tras el desalojo de caché sin
aliasing.

**Consecuencia.** La duración sigue siendo objetivo de línea temporal, no
garantía de presentación física. Los fotogramas finales se reintentan con
contrapresión hasta aceptarse o hasta que el límite de estancamiento de 5 s falle
la transición; los intermedios pueden omitirse. Las instantáneas solo usan
objetivos privados; los diagnósticos (`status.runtime`) exponen progreso, ciclo
de vida, conteos e intervalos por salida y transición.

## La memoria se presupuesta por bytes, no solo por conteos

**Decisión.** Los fotogramas con cover-fit y los medios decodificados usan
cachés acotadas por entradas y bytes (`PRELOADED_BYTES_CAP = 8 MiB`,
`FRAME_CACHE_BYTES_CAP = 48 MiB`), las transiciones activas reservan fotogramas
contra `MAX_ACTIVE_FRAME_BYTES_PER_OUTPUT = 128 MiB` (instantánea de destino,
objetivos privados e intermedios de desenfoque), y la preparación pendiente
retiene como máximo `MAX_PENDING_PREPARED_BYTES_PER_OUTPUT = 64 MiB` de medios
decodificados. Un acierto de la caché de fotogramas reutiliza solo metadatos,
sin retener píxeles de origen ni enviar un trabajo de preparación. El
remuestreador CPU es un pase por filas en streaming con una sola asignación de
salida en lugar de un intermedio flotante de tamaño completo; el preparador
decodifica una imagen fija una sola vez mediante el sondeo nativo y descarta el
fotograma de sondeo de animación sin asignar un segundo fotograma completo. El
demonio limita el grupo de arenas de glibc al arrancar para reutilizar los
búferes liberados de decodificación/transición en lugar de retenerlos por hilo
trabajador.

**Por qué.** Los límites solo por conteo multiplicados por fotogramas 4K, las
pasadas redundantes de decodificación/sondeo, los intermedios flotantes de
tamaño completo y los conjuntos de objetivos por transición producían cientos de
megabytes residentes durante cambios de espacio normales. Las asignaciones
grandes liberadas también quedaban retenidas en arenas glibc por hilo, haciendo
que el RSS se estabilizara muy por encima del conjunto de trabajo vivo.

**Consecuencia.** La memoria escala con los presupuestos de bytes de salida y no
con la resolución del fondo ni con la ráfaga de eventos. A 1080p hasta cinco
transiciones animan a la vez; a 4K los presupuestos admiten una cada vez mientras
las peticiones en cola siguen ordenadas y toda transición iniciada completa. La
ruta de respaldo GPU limpia todos los fotogramas GPU accesibles y el estado de
presentación antes de cambiar a CPU, y `status.runtime` expone los diagnósticos
de bytes. `live/` acota los grupos de búferes retirados y de cementerio,
restaura una ranura tras un fallo de escritura SHM y mantiene como máximo una
llamada de fotograma pendiente por salida.

## Las llamadas de fotograma son de la salida, no de la transición

**Decisión.** El backend Wayland en vivo posee llamadas `wl_surface.frame` por
salida (etiquetadas con id de salida, secuencia y generación). Cada commit pide
una llamada antes de `commit`; la salida se abre para el siguiente fotograma
cuando llega el `Done` correspondiente o tras un respaldo de 50 ms. La
adquisición de ranuras SHM/DMA-BUF no bloquea e informa contrapresión; el
planificador reintenta con plazo explícito de 2 ms sin dormir ni sondear en la
ruta de pintado. El ciclo de medios se guía por referencias: existe una sesión
decodificadora nativa acotada por `(salida, ruta)` animada referenciada por un
origen de transición activo, un destino activo o la capa superior completada;
las sesiones sin referencia se detienen y reciclan sus hilos fuera del hilo de
pintado.

**Por qué.** Una transición no debe poseer ni reemplazar el estado de las
llamadas: perder o atribuir mal una llamada durante el trasiego de transiciones
congelaba la animación, y bloquear en un anillo de ranuras lleno bloqueaba todas
las transiciones activas de esa salida. Atar la reproducción directamente a un
destino completado detenía prematuramente decodificadores que aún necesitaba una
transición de vídeo saliente y arrancaba decodificadores obsoletos para
peticiones sustituidas.

**Consecuencia.** Una llamada perdida o una ranura ocupada no pueden congelar
permanentemente las animaciones; otras salidas siguen avanzando. Los fotogramas
GPU/CPU permanecen como instantáneas inmutables con conteo de referencias y
objetivos por transición, retirados cuando ya no los referencia ninguna
presentación/instantánea. Los fotogramas de vídeo en vivo actualizan las
instantáneas de origen/destino de la transición activa sin reiniciar relojes; un
decodificador atrasado mantiene visible el último fotograma válido y descarta
fotogramas tardíos con contadores. Los fallos GPU siguen volviendo a CPU y
registran `fallback_reason`.

## Multimedia nativa dentro del motor de fondos

**Decisión.** Los fondos GIF y vídeo se decodifican nativamente con las
bibliotecas C de FFmpeg (`libavformat`/`libavcodec`/`libavutil`/`libswscale`),
envueltas por un pequeño shim C en `crates/lugwall-wallpaper/src/media`. El motor
de fondos posee el sondeo/primer fotograma, la generación nativa de póster JPEG,
los hilos decodificadores, los fotogramas BGRA inmutables con marca de tiempo y
el bucle. No se lanza `mpvpaper` ni otro proceso reproductor externo; el hilo de
pintado solo planifica fotogramas.

**Por qué.** Delegar la animación a un reproductor externo separaba el fondo de
las transiciones de Lugwall: el vídeo saliente podía detenerse durante un cambio,
el póster y la paleta dependían de un comando `ffmpeg` externo y el estado de
reproducción no pertenecía al ciclo de recursos del motor. La decodificación
nativa permite que los fotogramas GIF/vídeo entren al mismo compositor
concurrente de transiciones que las imágenes estáticas, mantiene los medios
vivos mientras una transición los referencia y hace que los diagnósticos
informen fotogramas decodificados/presentados/descartados y errores del
decodificador.

**Consecuencia.** Compilar requiere `pkg-config` y bibliotecas de desarrollo de
FFmpeg; los paquetes dependen de `ffmpeg` en ejecución. El ABI de FFmpeg queda
aislado tras `ffmpeg_shim.c` con manejadores opacos y salida BGRA empaquetada. Un
`sync_channel(2)` acotado por sesión más la cola pendiente del motor ofrecen
contrapresión; los fotogramas tardíos se descartan en lugar de retrasar relojes.
`status.player` informa `native`; solo se reproducen fotogramas de vídeo (sin
audio), las transiciones aplican el efecto configurado también a medios animados,
y el muestreo directo de vídeo de `lugwall palette generate` conserva su ruta
opcional con el ejecutable `ffmpeg`.

## Las transiciones renderizan; el motor planifica

**Decisión.** El contrato de render compartido (`Effect`, `Easing`, `Direction`,
`TransitionSpec`) vive una vez en `lugwall-core::render`. `lugwall-cpu::Transition`
posee el trabajo por píxel CPU y las entradas de fotograma compartidas; `Engine`
posee la admisión ordenada, relojes independientes por tiempo transcurrido,
finalización/liberación del ciclo, selección de composición, reintentos de
contrapresión y presentación. Los efectos siguen siendo variantes resueltas con
`match`, y `Transition::prepare` ejecuta la configuración propia del efecto antes
de arrancar el reloj. `FrameTransition::render` recibe cada tick los fotogramas
inmutables actuales de origen/destino para que los medios en vivo actualicen la
transición sin reiniciarla.

**Por qué.** Añadir un efecto no debe duplicar admisión, cadencia, composición ni
comportamiento Wayland. Mantener los relojes independientes del conteo de
fotogramas hace que una transición ocluida o con contrapresión termine igualmente
en su propia línea temporal.

**Consecuencia.** El antiguo modelo de cancelación de pintado único y las épocas
de generación desaparecen. `pacing::FrameScheduler` sigue siendo un ayudante puro
de 60 Hz para pruebas/métricas, mientras el progreso en vivo se calcula con
tiempo transcurrido; los duplicados se limitan a eventos consecutivos idénticos
para la misma salida, y `duration_ms` no es garantía de presentación extremo a
extremo.

## Los backends gráficos comparten un flujo

**Decisión.** El renderizado se divide en un trait `FrameRenderer` neutral
respecto al backend, implementado por un adaptador CPU sobre el crate
`lugwall-cpu` y un adaptador GPU opcional sobre `lugwall-gpu`, seleccionado al
arrancar el demonio según `[graphics] backend`. Las características `live`
(layer-shell Wayland) y `gpu` (Vulkan) son independientes; las compilaciones
empaquetadas activan `live,gpu`, mientras `live` sola presenta fotogramas CPU vía
`wl_shm`. La ruta GPU usa Vulkan directo mediante `ash` (cargado dinámicamente en
tiempo de ejecución) con renderizado headless y presentación `linux-dmabuf`; no
usa `wgpu`, EGL ni una swapchain.

**Por qué.** La ruta Wayland debe evitar viajes GPU → CPU → GPU, así que el
renderizador no puede ser independiente de la presentación: `auto` solo elige la
GPU cuando se puede negociar un modificador de formato DMA-BUF con el compositor;
si no, la CPU es más rápida en conjunto. `wgpu` no podía exportar/importar memoria
externa con el MSRV de Rust 1.88 del proyecto cuando se implementó esto, y una
swapchain ocultaría la negociación de modificadores y el control de
sincronización explícita. Vulkan directo con `ash` no necesita bibliotecas del
sistema en compilación (carga `libvulkan.so.1` dinámicamente y vuelve a CPU si
falta), expone modificadores de formato DRM y sincronización explícita, y
mantiene pocas dependencias. Todo el `unsafe` de Vulkan está confinado en
`lugwall-gpu/src/vk/`; los ioctls de syncobj DRM para presentación explícita
viven en `crates/lugwall-wallpaper/src/live/sync.rs`. La decodificación y la extracción de
paleta se quedan en CPU: la paleta trabaja sobre una miniatura de 160 px donde una
transferencia cuesta más que el cálculo, y la decodificación es la etapa de
entrada compartida.

**Consecuencia.** CPU y GPU usan los mismos tipos de efecto/easing/dirección de
`lugwall-core` y producen los mismos fotogramas lógicos; las pruebas de corrección
fijan tolerancias de escala y transición (como máximo un nivel de 8 bits de
diferencia en remuestreo y efectos de coma flotante, extremos exactos, paletas
idénticas porque la extracción es código CPU compartido). `lugwall-cpu` posee las
pruebas de referencia de efectos y la implementación cover-fit. Un fallo de
render GPU cambia el motor a CPU en ejecución, un fallo DMA-BUF vuelve a lectura
`wl_shm` por salida, y cambiar `graphics.backend` exige reiniciar el demonio
(`daemon.reload` conserva el renderizador activo). El diagnóstico se añade en
`status.graphics` sin cambiar los campos existentes. Los ejemplos de benchmark
(`graphics_bench`, `palette_bench`, `transition_bench`) y las tolerancias
documentadas respaldan las afirmaciones de rendimiento; la selección `auto` se
basa en capacidades (disponibilidad de DMA-BUF), no en un heurístico de tamaño
por carga, y el usuario puede forzar `cpu` o `gpu`.

## La publicación está serializada

**Decisión.** El trabajador, la pasada de arranque y `theme set` comparten un
bloqueo de publicación. Cada cadena recibe un `seq` monotónico que se persiste con
el último resumen y se transporta en los eventos.

**Por qué.** `palette.json`, los archivos renderizados y la paleta en memoria del
demonio nunca deben describir fondos distintos. Los clientes necesitan ordenar
notificaciones entre reinicios del demonio.

**Consecuencia.** Un hook lento retrasa la siguiente cadena, y dos procesos (el
demonio más un `palette generate` local) todavía pueden competir porque el bloqueo
no cubre otro proceso. Consulta [Limitaciones](../../reference/limitations/).
