---
title: Mapeo de paleta
description: Cómo deriva Lugwall las asignaciones clara y oscura y el compañero base16.
---

El motor de color produce dos asignaciones (oscura y clara) a partir de un color
fuente, además de un compañero base16 de 16 ranuras. Esta página documenta cómo se
deriva cada valor, para que quien escribe una plantilla sepa qué esperar. El mismo
documento se exporta a `~/.cache/lugwall/palette.json` y se usa como contexto de
las plantillas.

## Color fuente

El color fuente viene del fondo de pantalla (o de `--color`):

1. Se decodifica el primer fotograma (una imagen estática, el primer fotograma de
   un GIF o el de un vídeo: los cambios de espacio del demonio muestrean el
   póster decodificado nativamente por `lugwall-wallpaper`, mientras que el
   muestreo directo de vídeo de `lugwall palette generate` usa `ffmpeg`) y se
   reduce para caber en 160×160 píxeles.
2. Los píxeles con alfa ≥ 128 se agrupan por RGB de 5 bits.
3. Cada grupo se puntúa por `población × (0,25 + saturación media + bonus de
   luminosidad media)`.
4. Mientras quede algún grupo con saturación media ≥ 0,2, se ignoran los grupos
   casi grises, para que una minoría colorida gane a un fondo plano. Una imagen
   totalmente gris conserva todos los grupos y elige la media del grupo con mejor
   puntuación; la media muestreada es el respaldo de último recurso cuando no se
   puede elegir ningún grupo. Una imagen sin píxeles opacos es un error.

La media muestreada también decide `variant_mode = "auto"`: una luminancia relativa
media superior a 0,55 selecciona la asignación clara.

## Variantes

`[palette] scheme` elige la croma del acento y los desplazamientos de tono:

| Esquema | Croma | Tono secundario | Tono terciario |
|---|---|---|---|
| `default` | 1,00 | +30° | +60° |
| `vibrant` | 1,35 | +40° | +80° |
| `expressive` | 1,20 | +60° | +120° |
| `neutral` | 0,35 | +20° | +40° |
| `monochrome` | 0,05 | 0° | 0° |

Los mínimos de legibilidad escalan con la croma de la variante, así que `vibrant`
sigue siendo más saturada que `default`, `default` más que `neutral` y `neutral`
más que `monochrome`, para cualquier color fuente.

`[palette] contrast` (-1,0 … 1,0) amplía (positivo) o reduce (negativo) la
distribución tonal: escala la luminosidad del fondo y cada elevación de superficie.

## Roles

| Rol | Derivación |
|---|---|
| `primary` | El acento: tono de la fuente, saturación escalada por la variante, luminosidad limitada a 0,62–0,85 (oscuro) o 0,20–0,42 (claro). |
| `on_primary`, `on_secondary`, `on_tertiary`, `on_error` | El texto con mejor contraste WCAG (`#ffffff` o `#1a1c1e`) sobre el rol correspondiente. |
| `primary_container`, `secondary_container`, `tertiary_container` | Color base mezclado con `background` con un peso de fondo del 72 % (oscuro) o 82 % (claro); `on_*_container` es el mejor texto sobre él. |
| `secondary`, `tertiary` | Tono de la fuente más los desplazamientos de la variante, saturación ×0,8 y ×0,9 con un mínimo escalado por la croma, luminosidad limitada a 0,35–0,70. |
| `error` | Tono 4°, saturación 72 %, matizado como un primario para la asignación. |
| `error_container` | `error` mezclado con `background` con un peso de fondo del 72 % (oscuro) o 85 % (claro); `on_error` / `on_error_container` son el mejor texto sobre cada uno. |
| `background` / `surface` | Tono de la fuente al 10 % de saturación, luminosidad 0,055 × dispersión (oscuro) o 0,965 ÷ dispersión (claro), con `dispersión = 1 + 0,4 × contraste`. |
| `surface_dim` / `surface_bright` | El fondo desplazado 0,015 × dispersión / 0,06 × dispersión (oscuro) o 0,015 × dispersión / 0,005 × dispersión (claro); la asignación clara baja en vez de subir. |
| `surface_container_*` | El fondo elevado en pasos de 0 (lowest), 0,03 (low), 0,055, 0,085 (high) y 0,12 (highest) × dispersión; la asignación clara baja en vez de subir. |
| `on_background` / `on_surface` | El mejor texto sobre el fondo. |
| `surface_variant` | El fondo elevado 0,09 × dispersión; `on_surface_variant` es el mejor texto sobre él. |
| `outline` / `outline_variant` | `on_surface` mezclado con `background` con un peso de fondo del 55 % / 75 % (oscuro) o 45 % / 68 % (claro). |
| `inverse_surface` | Tono primario con 8 % de saturación y luminosidad 0,90 (oscuro) o 12 % de saturación y luminosidad 0,12 (claro); `inverse_on_surface` es el mejor texto sobre él. |
| `inverse_primary` | El tono primario de la asignación opuesta. |
| `shadow`, `scrim` | Negro opaco. |

## Compañero base16

| Ranura | Derivación |
|---|---|
| `base00` | `background` |
| `base01`, `base02` | Rampa fondo→texto al 10 % / 22 % (oscuro) o 6 % / 12 % (claro) |
| `base03` | `outline` |
| `base04`, `base05`, `base06` | Rampa al 55 %, 72 %, 85 % |
| `base07` | `on_background` |
| `base08` | `error` |
| `base09` | `error` mezclado 45 % con `tertiary` |
| `base0A` | `tertiary` mezclado 35 % con `error`, elevado 6 % |
| `base0B` | `tertiary` |
| `base0C` | `tertiary` mezclado 50 % con `primary` |
| `base0D` | `primary` |
| `base0E` | `primary` mezclado 45 % con `error` |
| `base0F` | `error` mezclado 50 % con `secondary`, elevado 3 % (oscuro) o reducido 3 % (claro) |

`base04` … `base07` es una rampa monótona fondo→primer plano (`background`
mezclado hacia `on_background`; los porcentajes son el peso del primer plano);
`base05` es un gris, nunca el primer plano en sí.
