---
title: CLI
description: Comandos locales de paleta y plantillas, más los comandos del demonio servidos por JSON-RPC.
---

`lugwall` tiene dos tipos de comandos: **locales**, que se ejecutan en tu proceso
y no necesitan demonio (generación de paletas, exportación JSON, renderizado de
plantillas y catálogo de plantillas, lectura de configuración), y **del demonio**,
que hablan JSON-RPC con el demonio (pintado, previsualizaciones, override
claro/oscuro, estado, caché y eventos).

`lugwall` es la interfaz, incluido el ciclo de vida del demonio. No hay un segundo
ejecutable: el demonio es `lugwall` ejecutándose en su modo oculto
`lugwall __daemon`, como proceso independiente sin comandos públicos propios.
Nunca necesitas llamar a ese modo directamente: `lugwall daemon run` lo inicia,
`lugwall daemon restart` lo reemplaza y `lugwall daemon stop` lo termina.

Códigos de salida: `0` éxito, `1` error del motor, `2` error de uso, `3` demonio
inalcanzable. `--json` imprime respuestas JSON crudas para los comandos (`events`
siempre emite una notificación por línea).

## Fondos de pantalla (demonio)

```bash
lugwall set ~/walls/hero.jpg                # fondo + paleta + JSON + plantillas
lugwall set ~/walls/hero.jpg -m DP-1 -w 3   # una salida y un espacio concretos
lugwall set ~/walls/hero.jpg --wallpaper-only   # solo pinta, sin paleta
lugwall wallpaper set …                     # la misma forma explícita
lugwall wallpaper get [-m DP-1] [-w 3]
lugwall wallpaper list
lugwall wallpaper preview ~/walls/other.jpg [-m DP-1]
lugwall wallpaper preview-clear [-m DP-1]
lugwall wallpaper transition [NAME] [--easing CURVE] [--duration-ms MS]   # sin argumentos: imprime todo
```

`--only-if-missing` convierte `set` en una operación vacía para un espacio que ya
tiene asignación, que es lo que necesita un barrido de siembra. La CLI no tiene
verbo de lote; los clientes programáticos actualizan el conjunto completo de
espacios de un monitor con el
[método IPC `wallpaper.set_batch`](../../reference/ipc/#métodos).

`wallpaper transition` acepta `slide`, `fade`, `zoom`, `blur`, `wipe`, `circle`,
`split` o `none` (alias `cut`), `--easing` acepta `linear`, `ease-in`,
`ease-out` o `ease-in-out`, y `--duration-ms`/`--duration` acepta un entero
`50..=2000`. Cualquier opción se puede pasar sola; el demonio valida todos los
valores de forma atómica, los aplica a las transiciones futuras, los persiste en
`config.toml` y devuelve `{transition, easing, duration_ms}`.

## Paleta (local)

```bash
lugwall palette generate ~/walls/hero.jpg    # extrae, exporta JSON, renderiza
lugwall palette generate --color '#4a7ebb'   # desde un color, sin imagen
lugwall palette generate ~/walls/hero.jpg --mode light --no-cache --no-templates
lugwall palette show                          # la paleta exportada
lugwall palette show --mode light             # la otra asignación
lugwall palette show --path /tmp/palette.json
lugwall palette render 'bg={{ colors.background.hex }}'
```

`palette generate` escribe `~/.cache/lugwall/palette.json` y después renderiza
cada plantilla configurada. `--no-templates` termina después de la exportación.

## Plantillas (local)

```bash
lugwall template list                  # qué se renderiza dónde y desde qué archivo
lugwall template list --defaults       # + los ejemplos del sistema disponibles
lugwall template render                # vuelve a renderizar desde palette.json
lugwall template render gtk3 waybar    # solo esas entradas
lugwall template render --palette /tmp/palette.json
lugwall template init                  # copia los ejemplos (nunca sobrescribe)
lugwall template init --force
lugwall template restore gtk3          # devuelve un ejemplo por defecto (nombre de entrada o de archivo)
```

## Tema (demonio)

```bash
lugwall theme get            # variante, override, variant_mode
lugwall theme set dark       # explícito, persistido entre reinicios
lugwall theme set light
lugwall theme set auto       # vuelve a [theme] variant_mode
```

## Demonio

```bash
lugwall daemon run            # inicia separado; termina cuando el demonio está listo
lugwall daemon start          # alias de run
lugwall daemon run --foreground   # se queda adjunto (unidad de usuario, depuración)
lugwall daemon restart        # detiene si está en marcha y vuelve a iniciar
lugwall daemon status
lugwall daemon stop
lugwall status                # motores, backend gráfico, estado degradado, última cadena
lugwall reload                # vuelve a leer config.toml y repinta
lugwall events [--event palette.changed]
```

Por qué existe un proceso separado: el fondo debe sobrevivir al comando que lo
estableció, animar sus transiciones, poseer una superficie layer-shell por salida
en el hilo que las creó y mantener los hilos decodificadores nativos de
reproducción. Todo lo demás se ejecuta en tu proceso. Solo hay un ejecutable: el demonio es `lugwall` ejecutándose
en su modo oculto `__daemon`, así que el proceso sigue siendo identificable
—`pgrep -af 'lugwall __daemon'`, `systemctl --user status lugwall`—. Ese modo
interno solo acepta opciones de transporte (`--foreground`, `--socket`,
`--config`, `--state`); la CLI es la superficie de comandos y la unidad de usuario
invoca `/usr/bin/lugwall __daemon --foreground` directamente.

## Caché y configuración (demonio / local)

```bash
lugwall cache info
lugwall cache clear palette|posters|all
lugwall config get            # cada clave con su origen
lugwall config get palette.scheme
lugwall config path           # el archivo de configuración en uso
```

`lugwall status` también imprime el backend del fondo (`wayland` o `null`) y una
línea `graphics:` con el renderizador
seleccionado, el dispositivo y el método de presentación; `--json` devuelve el
objeto `graphics` completo documentado en la
[referencia IPC](../../reference/ipc/#métodos).

## Opciones globales

```bash
lugwall --json …              # respuestas JSON crudas
lugwall --config /path/config.toml …
lugwall --socket /path/lugwall.sock …
```
