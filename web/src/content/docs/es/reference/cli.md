---
title: CLI
description: Comandos locales de paleta y plantillas, más los comandos del demonio servidos por JSON-RPC.
---

`wallflux` tiene dos tipos de comandos: **locales**, que se ejecutan en tu proceso
y no necesitan demonio (generación de paletas, exportación JSON, renderizado de
plantillas y catálogo de plantillas, lectura de configuración), y **del demonio**,
que hablan JSON-RPC con el demonio (pintado, previsualizaciones, override
claro/oscuro, estado, caché y eventos).

`wallflux` es la interfaz, incluido el ciclo de vida del demonio. No hay un segundo
ejecutable: el demonio es `wallflux` ejecutándose en su modo oculto
`wallflux __daemon`, como proceso independiente sin comandos públicos propios.
Nunca necesitas llamar a ese modo directamente: `wallflux daemon run` lo inicia,
`wallflux daemon restart` lo reemplaza y `wallflux daemon stop` lo termina.

Códigos de salida: `0` éxito, `1` error del motor, `2` error de uso, `3` demonio
inalcanzable. `--json` imprime respuestas JSON crudas para los comandos (`events`
siempre emite una notificación por línea).

## Fondos de pantalla (demonio)

```bash
wallflux set ~/walls/hero.jpg                # fondo + paleta + JSON + plantillas
wallflux set ~/walls/hero.jpg -m DP-1 -w 3   # una salida y un espacio concretos
wallflux set ~/walls/hero.jpg --wallpaper-only   # solo pinta, sin paleta
wallflux wallpaper set …                     # la misma forma explícita
wallflux wallpaper get [-m DP-1] [-w 3]
wallflux wallpaper list
wallflux wallpaper preview ~/walls/other.jpg [-m DP-1]
wallflux wallpaper preview-clear [-m DP-1]
wallflux wallpaper transition [NAME] [--easing CURVE]   # sin argumentos: imprime ambos
```

`--only-if-missing` convierte `set` en una operación vacía para un espacio que ya
tiene asignación, que es lo que necesita un barrido de siembra. La CLI no tiene
verbo de lote; los clientes programáticos actualizan el conjunto completo de
espacios de un monitor con el
[método IPC `wallpaper.set_batch`](../../reference/ipc/#métodos).

`wallpaper transition` acepta `slide`, `fade`, `zoom`, `blur`, `wipe`, `circle`,
`split` o `none` (alias `cut`), y `--easing` acepta `linear`, `ease-in`,
`ease-out` o `ease-in-out`. Cualquiera de las dos opciones se puede pasar sola.

## Paleta (local)

```bash
wallflux palette generate ~/walls/hero.jpg    # extrae, exporta JSON, renderiza
wallflux palette generate --color '#4a7ebb'   # desde un color, sin imagen
wallflux palette generate ~/walls/hero.jpg --mode light --no-cache --no-templates
wallflux palette show                          # la paleta exportada
wallflux palette show --mode light             # la otra asignación
wallflux palette show --path /tmp/palette.json
wallflux palette render 'bg={{ colors.background.hex }}'
```

`palette generate` escribe `~/.cache/wallflux/palette.json` y después renderiza
cada plantilla configurada. `--no-templates` termina después de la exportación.

## Plantillas (local)

```bash
wallflux template list                  # qué se renderiza dónde y desde qué archivo
wallflux template list --defaults       # + los ejemplos del sistema disponibles
wallflux template render                # vuelve a renderizar desde palette.json
wallflux template render gtk3 waybar    # solo esas entradas
wallflux template render --palette /tmp/palette.json
wallflux template init                  # copia los ejemplos (nunca sobrescribe)
wallflux template init --force
wallflux template restore gtk3          # devuelve un ejemplo por defecto (nombre de entrada o de archivo)
```

## Tema (demonio)

```bash
wallflux theme get            # variante, override, variant_mode
wallflux theme set dark       # explícito, persistido entre reinicios
wallflux theme set light
wallflux theme set auto       # vuelve a [theme] variant_mode
```

## Demonio

```bash
wallflux daemon run            # inicia separado; termina cuando el demonio está listo
wallflux daemon start          # alias de run
wallflux daemon run --foreground   # se queda adjunto (unidad de usuario, depuración)
wallflux daemon restart        # detiene si está en marcha y vuelve a iniciar
wallflux daemon status
wallflux daemon stop
wallflux status                # motores, backend gráfico, estado degradado, última cadena
wallflux reload                # vuelve a leer config.toml y repinta
wallflux events [--event palette.changed]
```

Por qué existe un proceso separado: el fondo debe sobrevivir al comando que lo
estableció, animar sus transiciones, poseer una superficie layer-shell por salida
en el hilo que las creó y mantener los hijos de `mpvpaper`. Todo lo demás se
ejecuta en tu proceso. Solo hay un ejecutable: el demonio es `wallflux` ejecutándose
en su modo oculto `__daemon`, así que el proceso sigue siendo identificable
—`pgrep -af 'wallflux __daemon'`, `systemctl --user status wallflux`—. Ese modo
interno solo acepta opciones de transporte (`--foreground`, `--socket`,
`--config`, `--state`); la CLI es la superficie de comandos y la unidad de usuario
invoca `/usr/bin/wallflux __daemon --foreground` directamente.

## Caché y configuración (demonio / local)

```bash
wallflux cache info
wallflux cache clear palette|posters|all
wallflux config get            # cada clave con su origen
wallflux config get palette.scheme
wallflux config path           # el archivo de configuración en uso
```

`wallflux status` también imprime el backend del fondo (`wayland` o `null`) y una
línea `graphics:` con el renderizador
seleccionado, el dispositivo y el método de presentación; `--json` devuelve el
objeto `graphics` completo documentado en la
[referencia IPC](../../reference/ipc/#métodos).

## Opciones globales

```bash
wallflux --json …              # respuestas JSON crudas
wallflux --config /path/config.toml …
wallflux --socket /path/wallflux.sock …
```
