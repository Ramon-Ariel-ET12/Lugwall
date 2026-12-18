---
title: Decisiones de diseño
description: Las restricciones que dieron forma a los límites de crates, los formatos de datos y el comportamiento del demonio.
---

Estas son las decisiones que explican la forma del código. Cada una indica el
motivo y la consecuencia que notarás al usar o cambiar Wallflux.

## Dos motores que no se conocen

**Decisión.** `wallflux-wallpaper` y `wallflux-colors` dependen solo de
`wallflux-core`. La capa de aplicación `wallflux` es el único crate que enlaza
ambos.

**Por qué.** El motor de color no tiene conocimiento del escritorio: extrae una
paleta y renderiza archivos de texto. El motor de fondos no tiene conocimiento de
paletas. Mantener fuera esa arista permite que los comandos locales usen colores
sin demonio ni compositor, y evita que un fallo de presentación deforme el modelo
de color.

**Consecuencia.** Una función que abarca ambos motores (la cadena fondo → paleta →
plantillas) pertenece a `wallflux`, no a ninguno de los motores.

## Los archivos se declaran, nunca se suponen

**Decisión.** No hay destinos de tema integrados. Un archivo se renderiza solo
porque existe una entrada `[templates.<name>]`, y la entrada nombra tanto el origen
como el destino.

**Por qué.** Wallflux sabe renderizar texto para una paleta; no sabe qué hoja de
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
(`wallflux palette render`) comparten el mismo entorno.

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

**Decisión.** `wallflux` es la superficie de comandos, incluidos
`daemon run|restart|status|stop`, y es el único ejecutable. El demonio se ejecuta
como el mismo ejecutable en un modo oculto `wallflux __daemon` que solo acepta
opciones de transporte y nunca un comando público.

**Por qué.** Una sola interfaz evita dos implementaciones del mismo verbo. Un solo
ejecutable también elimina un segundo binario que compilar, instalar y mantener
sincronizado, mientras que el modo oculto sigue haciendo identificable el proceso
de larga duración en `ps`, `pgrep`, systemd y los registros.

**Consecuencia.** `wallflux daemon run` (alias `start`) lanza el ejecutable actual
`wallflux` con `__daemon --foreground` y una tubería de disponibilidad, y termina
con el resultado real de arranque del hijo. La disponibilidad se publica después
de la paleta y el pintado iniciales, con un límite de 10 segundos, así que un
cliente puede arrancar de inmediato sin repintar sobre el demonio. La unidad de
usuario ejecuta `/usr/bin/wallflux __daemon --foreground` directamente para que
systemd supervise el proceso demonio. Ejecuta uno u otro, no ambos.

## Las superficies se quedan en su hilo creador

**Decisión.** El demonio es dueño de una superficie layer-shell por salida,
creada y pintada en el mismo hilo. Cada pintado se encola a ese hilo.

**Por qué.** Pintar una superficie Wayland desde otro hilo no llega a la pantalla.
Por eso el observador de espacios de trabajo y el trabajador del flujo solo envían
señales; nunca pintan directamente.

**Consecuencia.** El apagado cancela los ayudantes activos y espera hasta 6
segundos al hilo de pintado (cubre el fence Vulkan de 5 s), después detiene los
reproductores externos y sella el hub de eventos con el último aviso
`stopping`.

## Una animación por cambio de espacio de trabajo

**Decisión.** Un cambio anima una vez, con la `[wallpaper] transition`
configurada. Las dos reafirmaciones posteriores del demonio son cortes forzados
(espaciados por `settle / 2`); los repintados duplicados por eventos de un destino
ya mostrado se omiten.

**Por qué.** El compositor ya anima el cambio. Un segundo pintado completo repite
la transición después de que el espacio cambió, y se percibe como un deslizamiento
extra. Las reafirmaciones existen para corregir un fotograma que el compositor
sustituyó por su instantánea anterior; no deben animar.

**Consecuencia.** Los clientes que quieren colores nuevos después de un cambio
deben llamar a `wallflux palette generate`, no a `wallflux set`. Una transición
interrumpida por una petición nueva marca el monitor como incompleto para que el
siguiente repintado no pueda omitirse.

## Las transiciones renderizan; el motor anima

**Decisión.** `transition::Transition` posee el trabajo por píxel de cada efecto
y las entradas compartidas: fotogramas, geometría, dirección, progreso y
suavizado. `Engine` posee el bucle de animación: planificación, cancelación,
selección del fotograma anterior, presentación en el backend y fotograma final.
Los efectos son variantes de un enum resueltas con un `match`, no una jerarquía
de traits ni un registro. La preparación cara de cada efecto (tablas y búferes de
`blur`, `zoom`, `circle`) se ejecuta en `Transition::prepare` antes de arrancar el
reloj.

**Por qué.** Un efecto nuevo debe añadir un renderizador y pruebas sin duplicar el
bucle, la cadencia, la cancelación ni la interacción con Wayland. La misma
separación mantiene el trabajo específico de cada efecto fuera del estado del
motor.

**Consecuencia.** El módulo privado `pacing::FrameScheduler` es una función pura
del tiempo transcurrido: plazos nominales de 60 Hz, progreso a partir de
`elapsed / duration_ms`, muestras atrasadas omitidas en lugar de renderizarse
obsoletas, y un fotograma final exacto programado en `duration_ms`. Los tiempos
se dividen en etapas: `Transition::prepare` se ejecuta antes del reloj de la
animación, y el renderizado síncrono de cada fotograma y su llamada a
`SurfaceBackend::show` retrasan ese fotograma y la finalización total. Por tanto,
`duration_ms` es un objetivo de la línea temporal, no una garantía de principio a
fin ni de presentación física; una llamada al backend completada no demuestra que
el compositor la haya presentado. La cancelación se comprueba antes de la
preparación, después de la preparación y antes de cada fotograma; un pintado
sustituido nunca envía un primer fotograma obsoleto, mantiene `last_frame` en el
fotograma enviado anteriormente y deja el monitor marcado como incompleto. La
cancelación de pintados se sigue por monitor, más una época global para
peticiones que no nombran salida; un pintado en un monitor ya no corta la
transición en curso de otro monitor.

## Los backends gráficos comparten un flujo

**Decisión.** El renderizado se divide en un trait `FrameRenderer` neutral
respecto al backend con dos implementaciones: el renderizador de referencia CPU
en `wallflux-wallpaper` y un renderizador GPU opcional en el nuevo crate
`wallflux-gpu`, seleccionado al arrancar el demonio según `[graphics] backend`.
La ruta GPU usa Vulkan directo mediante `ash` (cargado dinámicamente en tiempo de
ejecución) con renderizado headless y presentación `linux-dmabuf`; no usa `wgpu`,
EGL ni una swapchain.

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
`wallflux-gpu/src/vk.rs`; los ioctls de syncobj DRM para presentación explícita
viven en un pequeño módulo en `live.rs`. La decodificación y la extracción de
paleta se quedan en CPU: la paleta trabaja sobre una miniatura de 160 px donde una
transferencia cuesta más que el cálculo, y la decodificación es la etapa de
entrada compartida.

**Consecuencia.** CPU y GPU producen los mismos fotogramas lógicos; las pruebas de
corrección fijan tolerancias de escala y transición (como máximo un nivel de 8
bits de diferencia en remuestreo y efectos de coma flotante, extremos exactos,
paletas idénticas porque la extracción es código CPU compartido). Un fallo de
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
