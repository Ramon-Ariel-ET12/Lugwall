---
title: Inicio rápido
description: Pinta un fondo de pantalla, genera una paleta y renderiza tu primera plantilla.
---

Este recorrido supone que Lugwall está instalado y que estás en una sesión
Wayland. Los píxeles en vivo necesitan Hyprland (u otro compositor wlroots con
`zwlr_layer_shell_v1`); todo lo demás funciona sin compositor.

## 1. Iniciar el demonio

```bash
lugwall daemon run     # vuelve cuando el demonio informa de que está listo
lugwall status
```

```text
lugwall 0.2.3 · daemon up 12s · degraded: false
wallpaper: ready (wayland)
graphics: cpu · presentation: wl_shm
color: ready
theme: ready
last pipeline seq: 0
```

`daemon run` (alias `start`) inicia el demonio en segundo plano desde el mismo
ejecutable `lugwall`. `lugwall status` informa `degraded: true` cuando no hay un
compositor disponible, el backend del fondo seleccionado entre paréntesis
(`wayland` o `null`) y una línea `graphics:` con el renderizador y el método de
presentación activos (con una GPU física puede mostrar
`gpu (...) · presentation: dmabuf (explicit sync)`). La salida de la CLI está en
inglés.

## 2. Pintar un fondo de pantalla

```bash
lugwall set ~/walls/hero.jpg
```

Una llamada pinta la imagen, extrae una paleta, escribe
`~/.cache/lugwall/palette.json` y renderiza cada plantilla configurada. Una
configuración nueva no tiene entradas de plantilla, así que la primera ejecución
solo pinta y exporta la paleta.

Asigna una salida o un espacio de trabajo concreto con `-m` y `-w`:

```bash
lugwall set ~/walls/hero.jpg -m DP-1 -w 3
lugwall wallpaper get -m DP-1
```

## 3. Renderizar una plantilla

`config.toml` empieza vacío. Declara los archivos que quieres que Lugwall escriba:

```toml
[templates.gtk3]
output_path = "~/.config/gtk-3.0/gtk.css"
```

```bash
lugwall template init          # copia los ejemplos por defecto, sin sobrescribir
lugwall template list          # entradas, origen resuelto y destino
lugwall template render        # vuelve a renderizar desde el palette.json actual
```

:::tip
`lugwall template init` copia los ejemplos incluidos en
`~/.config/lugwall/templates/`. Edita o borra tus copias libremente; una copia
ausente vuelve al ejemplo instalado.
:::

## 4. Trabajar sin el demonio

La generación de paletas, la exportación JSON y el renderizado de plantillas son
comandos locales:

```bash
lugwall palette generate ~/walls/hero.jpg   # extrae + exporta + renderiza
lugwall palette show                        # imprime la paleta exportada
lugwall palette render 'bg={{ colors.background.hex }}'
lugwall palette generate --color '#4a7ebb' --no-templates
```

## Siguientes pasos

- [Fondos de pantalla](../../guides/wallpapers/): asignaciones, transiciones,
  fondos animados y cambios de espacio de trabajo.
- [Plantillas](../../guides/templates/): contexto, filtros, hooks y orden de
  búsqueda.
- [Referencia de configuración](../../reference/configuration/): cada clave, su
  valor por defecto y su variable de entorno.
