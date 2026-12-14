---
title: Mapeo de paleta
description: Cómo deriva Wallflux las asignaciones clara y oscura y el compañero base16.
---

El motor de color produce dos asignaciones (oscura y clara) a partir de un color
fuente, además de un compañero base16 de 16 ranuras. Esta página documenta cómo se
deriva cada valor, para que quien escribe una plantilla sepa qué esperar. El mismo
documento se exporta a `~/.cache/wallflux/palette.json` y se usa como contexto de
las plantillas.

## Color fuente

El color fuente viene del fondo de pantalla (o de `--color`):

1. Se decodifica el primer fotograma (una imagen estática, el primer fotograma de
   un GIF o el de un vídeo mediante `ffmpeg`) y se reduce a 160 px.
2. Los píxeles opacos se agrupan por RGB de 5 bits.
3. Cada grupo se puntúa por `población × (0,25 + saturación media + bonus de
   luminosidad media)`.
4. Mientras quede algún grupo saturado (≥ 0,2), se ignoran los grupos casi grises,
   para que una minoría colorida gane a un fondo plano. Una imagen totalmente gris
   cae a su color medio.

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
| `on_primary` | El texto con mejor contraste WCAG sobre `primary`. |
| `primary_container` | `primary` mezclado en el fondo (72 % oscuro / 82 % claro). |
| `on_primary_container` | El mejor texto sobre el contenedor. |
| `secondary`, `tertiary` | Tono de la fuente + los desplazamientos de la variante, ligeramente menos saturados. |
| `error` | Tono 4°, saturación 72 %: un rojo que se lee en ambas asignaciones. |
| `background` / `surface` | Tono de la fuente al 10 % de saturación, luminosidad 0,055 × dispersión (oscuro) o 0,965 ÷ dispersión (claro). |
| `surface_container*` | El fondo elevado en pasos (0,03; 0,055; 0,085; 0,12); la asignación clara baja en vez de subir. |
| `on_background` / `on_surface` | El mejor texto sobre el fondo. |
| `surface_variant` | El fondo elevado 0,09; `on_surface_variant` es el mejor texto sobre él. |
| `outline` / `outline_variant` | El color de texto mezclado 55 % / 75 % en el fondo (oscuro) o 45 % / 68 % (claro). |
| `inverse_surface`, `inverse_on_surface`, `inverse_primary` | El tono de la asignación opuesta, para que una tarjeta invertida se lea correctamente. |
| `shadow`, `scrim` | Negro. |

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
| `base0F` | `error` mezclado 50 % con `secondary`, ajustado 3 % |

`base04` … `base07` es una rampa monótona fondo→primer plano; `base05` es un gris,
nunca el primer plano en sí.
