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
# ~/.config/wallflux/wallpapers/DP-1.toml
[workspaces]
"1" = "/home/u/walls/hero.jpg"
"3" = "/home/u/walls/forest.png"
```

```bash
wallflux set ~/walls/hero.jpg                 # espacio 1, primer monitor
wallflux set ~/walls/hero.jpg -m DP-1 -w 3    # salida y espacio concretos
wallflux wallpaper get -m DP-1 -w 3
wallflux wallpaper list
```

Un espacio de trabajo sin asignación conserva lo que ya está en pantalla. El
demonio no adivina la imagen de otro espacio, porque eso mostraría un fondo
equivocado durante una animación del compositor.

El directorio de asignaciones es `[wallpaper] dir`
(`$XDG_CONFIG_HOME/wallflux/wallpapers` por defecto). Las escrituras son atómicas.

## Qué hace un `set`

```text
pinta el fondo
  → extrae una paleta
    → escribe palette.json
      → renderiza cada plantilla configurada
```

`wallflux set --wallpaper-only` termina después de pintar. `--only-if-missing`
hace que la llamada no haga nada en un espacio que ya tiene asignación, que es lo
que necesita un barrido de siembra.

:::caution
Un segundo `set` es un segundo pintado, incluida la transición. Para actualizar
los colores después de cambiar de espacio de trabajo, ejecuta
`wallflux palette generate`: regenera el JSON y las plantillas sin volver a pintar.
:::

## Previsualizaciones

```bash
wallflux wallpaper preview ~/walls/other.jpg -m DP-1   # no se guarda
wallflux wallpaper preview-clear -m DP-1               # restaura la asignación
```

## Transiciones

```toml
[wallpaper]
transition = "slide"   # slide | fade | zoom | blur | wipe | circle | split | none (alias: cut)
duration_ms = 200      # 50..2000
easing = "ease-out"    # linear | ease-in | ease-out | ease-in-out
```

`transition` es la animación de cada pintado: un `set` explícito, una
previsualización y un cambio de espacio de trabajo. `wallflux wallpaper transition
[NAME]` imprime o cambia la transición del demonio en ejecución; añade
`--easing CURVE` (o pasa solo `--easing`) para cambiar la curva de progreso. Sin
ninguna de las dos opciones imprime ambos valores, y el archivo de configuración
es la fuente persistente.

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

`easing` usa por defecto el `ease-out` cúbico de las versiones anteriores;
también están disponibles `ease-in`, `ease-in-out` y `linear`.

`duration_ms` controla la línea temporal de la animación, no un plazo estricto de
principio a fin:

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
El compositor ya anima un cambio de espacio de trabajo. Wallflux anima ese
cambio una vez; las reafirmaciones posteriores del demonio usan un corte y se
omiten cuando el monitor ya muestra el destino.
:::

## Cambio de espacio de trabajo

Con Hyprland, el demonio observa
`$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket2.sock` y reacciona a
los eventos `focusedmon`, `workspace`, `moveworkspace`, `monitor*` y
`createworkspace`; después repinta cada monitor para su espacio visible.

En otro compositor, las asignaciones por monitor y por espacio siguen
funcionando y se mantienen aplicadas; solo se pierde el seguimiento automático.
Consulta [Limitaciones](../../reference/limitations/).

## Fondos animados

Los fondos GIF y de vídeo se entregan a `mpvpaper`, una instancia por monitor.
Wallflux no decodifica vídeo por sí mismo. Un fotograma póster une el cambio y la
paleta se extrae de ese póster (o de la imagen estática).

Sin `mpvpaper`, una asignación animada se informa como error del motor de fondos;
las imágenes estáticas no se ven afectadas.

## Modo degradado

Una compilación sin la característica `live`, o una sesión sin un compositor
compatible, sigue guardando asignaciones, generando paletas y renderizando
plantillas, pero nada llega a la pantalla. `wallflux status` informa
`degraded: true` y nombra el backend del fondo.
