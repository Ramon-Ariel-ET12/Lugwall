---
title: Plantillas
description: Renderiza plantillas de texto desde la paleta generada, con hooks, filtros y un catálogo de usuario/sistema.
---

Una plantilla es un archivo de texto UTF-8 con palabras clave `{{ … }}`. Wallflux
las resuelve contra la paleta generada y escribe el resultado en el destino
declarado en `config.toml`. No hay una lista de destinos conocidos: una hoja de
estilos GTK, una hoja de estilos de una barra, una paleta de terminal, una
configuración de compositor o un archivo JSON son todos plantillas.

La extensión del archivo no se interpreta: `.css`, `.conf`, `.ini`, `.lua`, `.kdl`,
`.toml`, `.json` o ninguna extensión son equivalentes. Lo que convierte un archivo
en plantilla son las palabras clave que contiene.

## Sintaxis

El lenguaje de plantillas es [MiniJinja](https://docs.rs/minijinja) con el
comportamiento estricto para valores indefinidos, cuatro filtros de color y un
filtro `shell_quote`. En la práctica una plantilla solo necesita sustitución de
variables:

```text
@define-color background {{ colors.background.hex }};
@define-color primary    {{ colors.primary.hex }};
```

El control de flujo está disponible cuando un formato lo necesita:

```text
{% if is_dark_mode %}
set -g status-style "fg={{ colors.on_primary.hex }}"
{% else %}
set -g status-style "fg={{ colors.primary.hex }}"
{% endif %}
```

:::danger
Una **variable indefinida es un error** (`template '<name>': undefined value`), así
que una errata como `{{ colors.primry.hex }}` falla de forma visible en lugar de
escribir una cadena vacía en tu tema. El texto que solo contiene `{{` está bien:
escríbelo como `{{ "{{" }}` cuando el formato de destino necesite un literal.
:::

## Contexto

```json
{
  "mode": "dark",              // la asignación activa
  "is_dark_mode": true,
  "scheme": "default",         // variante de la paleta
  "variant": "default",
  "image": "/path/wall.jpg",   // el origen (un color, con --color)
  "wallpaper": "/path/wall.jpg", // alias de image
  "colors": { "<role>": { … } },
  "base16": { "base00": { … }, … },
  "source": { … }              // el color a partir del cual se construyó la paleta
}
```

### Valores de color

Cada color está disponible en varias representaciones:

| Palabra clave | Ejemplo |
|---|---|
| `{{ colors.primary.hex }}` | `#4a7ebb` |
| `{{ colors.primary.hex_stripped }}` | `4a7ebb` |
| `{{ colors.primary.rgb }}` | `74,126,187` |
| `{{ colors.primary.rgba }}` | `74,126,187,1` |
| `{{ colors.primary.hsl }}` | `212,45%,51%` |
| `{{ colors.primary.red }}` / `.green` / `.blue` | `74`, `126`, `187` |

`base16.base00` … `base16.base0F` usan la misma forma. `source` tiene las mismas
representaciones pero sin el anidamiento `.default`/`.dark`/`.light` (es el color
a partir del cual se construyó la paleta, no un rol). Cuando la paleta se generó
con `--color`, el contexto también incluye `color` con esa cadena de entrada.

### Claro y oscuro

`{{ colors.primary.hex }}` es la asignación **activa** (la que nombra `mode`).
Ambas asignaciones están siempre disponibles:

```text
{{ colors.primary.default.hex }}   /* la activa */
{{ colors.primary.dark.hex }}      /* la asignación oscura */
{{ colors.primary.light.hex }}     /* la asignación clara */
```

Eso permite que una plantilla escriba ambos lados, o uno fijo independientemente
de `variant_mode`.

### Roles

`colors` contiene el conjunto completo de estilo Material:

```text
primary on_primary primary_container on_primary_container
secondary on_secondary secondary_container on_secondary_container
tertiary on_tertiary tertiary_container on_tertiary_container
error on_error error_container on_error_container
surface_dim surface surface_bright
surface_container_lowest surface_container_low surface_container
surface_container_high surface_container_highest
on_surface surface_variant on_surface_variant
background on_background outline outline_variant
inverse_surface inverse_on_surface inverse_primary shadow scrim
```

`base16` contiene las 16 ranuras clásicas (`base00` … `base0F`) derivadas de esos
roles; consulta [Mapeo de paleta](../palette/).

### Filtros

```text
{{ colors.primary.hex | lighten(0.15) }}
{{ colors.primary.hex | darken(0.10) }}
{{ colors.surface.hex | mix(colors.primary.hex, 0.25) }}
{{ colors.primary.hex | text_on }}        /* texto legible sobre ese color */
```

`lighten`/`darken` usan `0.1` por defecto, `mix` usa `0.5`. Las entradas de los
filtros pueden ser cualquier valor hexadecimal o uno de los nombres básicos
(`black`, `white`, `red`, `green`, `lime`, `blue`, `yellow`, `cyan`, `magenta`,
`orange`, `purple`, `gray`/`grey`), no solo valores del contexto.
`{{ value | shell_quote }}` entrecomilla un valor arbitrario como una palabra
de shell POSIX.

## Entradas

```toml
[templates.gtk3]
output_path = "~/.config/gtk-3.0/gtk.css"
```

Sin `input_path`, el origen se busca por el nombre de la entrada: primero
`<templates_dir>/gtk3` (o el primer `<templates_dir>/gtk3.<any>` ordenado),
después los directorios del sistema. Un nombre de entrada sin `input_path` solo
puede contener letras, dígitos y `_`; los nombres tipo ruta deben definir
`input_path`. `index` ordena los renderizados, `in_place` conserva el inodo para
los observadores de archivos, y `pre_hook`/`post_hook` son comandos `sh -c` que
se ejecutan desde el directorio que contiene `config.toml` alrededor de la
escritura **solo cuando cambian los bytes renderizados**:

```toml
[templates.hypr_lua]
output_path = "~/.config/hypr/generated/color.lua"
post_hook = "hyprctl reload"
```

:::note
Hyprland 0.5x se configura en Lua; el ejemplo `hypr_lua.lua` renderiza la tabla
de paleta que `hyprland.lua` requiere.
:::

Los hooks también pueden usar el contexto de la plantilla:
`post_hook = "hyprctl keyword general:col.active_border 'rgba({{ colors.primary.hex_stripped }}ee)'"`.

`{{ image }}` y `{{ wallpaper }}` se sustituyen como expansiones de las
variables de entorno `WALLFLUX_IMAGE` / `WALLFLUX_WALLPAPER`, nunca insertadas en
el código de shell, así que un nombre con comillas, `$()`, acentos graves, puntos
y coma, espacios o saltos de línea no puede ejecutar comandos (tampoco dentro de
un heredoc). Las rutas también están disponibles como
`$WALLFLUX_IMAGE`/`$WALLFLUX_WALLPAPER` en los hooks. Para otros valores no
confiables usa el filtro `shell_quote`, por ejemplo `{{ value | shell_quote }}`.

:::note
Los hooks se ejecutan solo cuando cambian los bytes renderizados, así que un hook
de recarga no cuesta nada si el fondo no cambia. Un hook que falla se informa
(componente `hooks`, `ok: false`) y hace fallar la pasada de tema.
:::

La publicación del tema es transaccional. Wallflux renderiza y resuelve todas las
entradas primero, prepara los archivos cambiados (incluido `palette.json`) en sus
directorios de destino y después los publica en orden con los hooks pre/post. Un
error de renderizado, un hook fallido o un error de publicación revierte todos
los archivos que el lote ya reemplazó e informa la etapa de tema como fallida,
así que una plantilla rota no puede dejar medio tema actualizado. La atomicidad
entre sistemas de archivos independientes no es posible con `rename`: un cierre
abrupto del proceso entre renombres puede dejar salidas completadas y copias
`.tmp.<pid>`, que la limpieza de temporales antiguos retira después. Los destinos
que son enlaces simbólicos se escriben a través del enlace en lugar de
reemplazarlos por un archivo regular.

:::caution
Los hooks agotan su tiempo a los 10 segundos y al agotarse se mata su grupo de
procesos. La salida estándar se drena y descarta, los errores se limitan a
64 KiB y el demonio cancela los hooks activos al apagarse. Un proceso en segundo
plano que deje un hook no mantiene esperando al hook (se cierran sus pipes),
aunque no se mata al salir normalmente. Un hook lento retrasa la siguiente
cadena, porque la publicación está serializada.
:::

Una entrada sin `output_path` es una **parcial solo para inclusión**: se compila y
se puede renderizar desde otra entrada, pero nunca se escribe:

```toml
[templates.css_vars]

[templates.panel]
output_path = "~/.cache/wallflux/panel.scss"
```

```text
{% include "css_vars" %}
```

## Búsqueda, siembra y restauración

```text
input_path configurado
    ↓ si el archivo desapareció / no está definido
~/.config/wallflux/templates/<name>[.<ext>]         (tu copia)
    ↓ si falta
/usr/local/share/wallflux/templates/<name>[.<ext>]  ($XDG_DATA_DIRS)
    ↓ si falta
/usr/share/wallflux/templates/<name>[.<ext>]
    ↓ si falta
un error claro que nombra cada directorio probado
```

- El paquete instala 17 ejemplos por defecto en
  `/usr/share/wallflux/templates/`: GTK 3/4 (`gtk3.css`, `gtk4.css`), Qt
  (`qt5ct.conf`, `qt6ct.conf`), KDE (`kde.colors`), la paleta Lua de Hyprland
  (`hypr_lua.lua`), una barra (`waybar.css`), terminales (`kitty.conf`, `foot.ini`,
  `alacritty.toml`), multiplexores (`zellij.kdl`, `tmux.conf`), una paleta de
  shell (`shell.scss`), variables CSS (`css_vars.css`), una paleta JSON
  (`palette.json`) y descriptores de metadatos (`cursor.theme`, `index.theme`).
  Son archivos normales: léelos, cópialos, edítalos.
- `wallflux template init` copia los ejemplos del sistema a tu directorio de
  plantillas. Los archivos existentes **nunca** se sobrescriben (`--force` sí lo
  hace). El demonio hace lo mismo una vez, cuando el directorio de plantillas del
  usuario todavía no existe, para que una instalación nueva tenga algo que
  personalizar.
- Borrar tu copia es seguro: el siguiente renderizado vuelve al ejemplo del
  sistema. Un `input_path` explícito ausente también recurre a la búsqueda por el
  nombre de la entrada.
- `wallflux template restore <name>` devuelve un ejemplo por defecto sobre tu
  copia; `<name>` puede ser el nombre de la entrada (`gtk3`) o el del archivo
  (`gtk3.css`).
- Un archivo ausente hace fallar toda la pasada de publicación: no se escribe
  nada y los archivos ya preparados para reemplazo se revierten.

`wallflux template list` muestra cada entrada configurada, el archivo al que se
resolvió, de dónde vino (`explicit`, `user`, `system`) y por qué una entrada no
puede renderizarse (`--defaults` también lista los ejemplos del sistema
disponibles).

## Renderizar desde una paleta existente

La paleta se exporta a `~/.cache/wallflux/palette.json` en cada cadena. Ese
documento es exactamente el contexto de las plantillas, así que se puede editar o
copiar y usar sin el fondo de pantalla:

```bash
wallflux palette generate ~/walls/hero.jpg     # extrae, exporta, renderiza
wallflux palette render 'bg={{ colors.background.hex }}'
wallflux template render                       # vuelve a renderizar desde palette.json
wallflux template render gtk3 --palette /tmp/palette.json
```

`wallflux palette generate` tiene las opciones complementarias: `--color '#rrggbb'`
en lugar de una imagen, `--mode auto|dark|light`, `--no-cache` y `--no-templates`
para terminar después de exportar el JSON.
