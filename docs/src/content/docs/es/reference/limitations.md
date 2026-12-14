---
title: Limitaciones
description: "Fronteras actuales: compatibilidad con compositores, herramientas opcionales, una paleta a la vez y alcance de la verificación."
---

Lo que Wallflux no afirma y dónde se detuvo la verificación. Nada de esto es un
plan; es la frontera actual.

## Compositor y reproducción

- **Los píxeles en vivo necesitan Hyprland (o un compositor wlroots con
  `zwlr_layer_shell_v1`).** La característica `live` está activada en la
  compilación empaquetada. Sin ella (o sin compositor) el demonio funciona en modo
  degradado: las asignaciones, las paletas, la exportación JSON y las plantillas
  funcionan, pero nada llega a la pantalla. `wallflux status` informa `degraded` y
  el backend del fondo.
- **El seguimiento de espacios de trabajo es específico de Hyprland.** El
  observador lee
  `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket2.sock` y procesa
  eventos `focusedmon`/`workspace`/`moveworkspace`/`monitor*`/`createworkspace`.
  En otro compositor, asigna por monitor/espacio explícitamente (`wallflux set`) y
  se mantendrán aplicados; solo se pierde el cambio automático.
- **Los fondos animados necesitan `mpvpaper`.** Wallflux no decodifica vídeo: entrega
  el archivo al reproductor, una instancia por monitor, y une el cambio con un
  fotograma póster. Sin `mpvpaper`, una asignación animada es un error informado
  por el motor de fondos (los fondos estáticos no se ven afectados).
- **El primer fotograma de un vídeo necesita `ffmpeg`.** Solo para la paleta. Sin
  él, no se pueden extraer los colores de un vídeo (el error nombra `ffmpeg`); los
  GIF se decodifican internamente y no necesitan nada.

## Color y temas

- **La paleta es una construcción propia de estilo Material de Wallflux**, no una
  reproducción byte a byte de Material You ni de otra herramienta. Los roles,
  rangos y el mapeo base16 están documentados en [Mapeo de paleta](../../guides/palette/).
- **Wallflux escribe archivos; no recarga aplicaciones.** Un `post_hook` es la
  forma de decirle a una barra, terminal o compositor que vuelva a leer sus
  colores. Qué archivo lee un programa y si necesita una señal de recarga depende
  de la entrada que escribas.
- **No se generan temas de iconos ni de cursores.** Un tema de cursor o iconos es
  arte, no una paleta; los ejemplos `cursor.theme`/`index.theme` incluidos solo
  registran los colores de la paleta como metadatos.
- **No se escribe la preferencia claro/oscuro del sistema.** Wallflux usaba
  `gsettings`; esa integración desapareció con el resto del código específico de
  escritorio. Escribe la preferencia tú mismo con una plantilla, o deja que las
  herramientas de la sesión lo hagan (el override de `theme set` solo decide qué
  asignación publica Wallflux).

## Concurrencia y múltiples escritores

- **Dentro del demonio se publica una paleta a la vez.** El trabajador, la pasada de
  arranque y `theme set` se serializan en un bloqueo de publicación, así que
  `palette.json`, los archivos renderizados y la paleta en memoria del demonio no
  pueden describir fondos distintos.
- **La CLI puede escribir mientras el demonio se ejecuta.** `wallflux palette
  generate` y `wallflux template render` escriben `palette.json` y las salidas de
  plantillas desde el proceso de quien llama; el bloqueo del demonio no cubre un
  segundo proceso. Los dos se sobrescribirían con la paleta del último escritor (y
  podrían ejecutar un hook dos veces). Usa uno u otro cuando haya una cadena en
  curso.
- **Un hook lento retrasa la siguiente cadena.** La publicación está serializada,
  así que un `post_hook` que llega a su límite de 10 s también retrasa un
  `wallpaper.set`/`theme.set` concurrente; el tiempo de espera de respuesta de 60 s
  de la CLI es el punto en el que informa un error de transporte aunque el demonio
  siga trabajando.
- **El apagado detiene primero el hilo de pintado.** Un `daemon.quit`/SIGTERM
  activa una señal de parada, espera hasta 1,5 s a un pintado en curso y después
  detiene los reproductores externos; un pintado bloqueado en un hook se omite, así
  que no queda ningún reproductor huérfano. El socket se enlaza antes del primer
  pintado, pero `wallflux daemon run` publica la disponibilidad solo después de que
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
  (`crates/wallflux-colors/tests/shipped_templates.rs`), así que una errata en el
  conjunto por defecto no puede publicarse.
- El comportamiento en vivo del backend layer-shell (píxeles reales) no puede
  cubrirse con la suite: necesita un compositor en ejecución. Se verificó
  manualmente en Hyprland (pintado, transiciones, cambio por espacio de trabajo,
  reproducción de vídeo con `mpvpaper`).
