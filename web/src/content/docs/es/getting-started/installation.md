---
title: Instalación
description: Instala Wallflux desde el AUR o compila el único ejecutable desde el código fuente.
---

Wallflux distribuye un único ejecutable, `wallflux`, que proporciona la CLI y el
proceso demonio en segundo plano. Instala uno de los paquetes del AUR o compílalo
desde el código fuente.

## Arch Linux

Dos paquetes del AUR se construyen desde este repositorio; elige uno:

| Paquete | Qué instala |
|---|---|
| `wallflux-bin` | ejecutable precompilado de la versión publicada (no necesita Rust) |
| `wallflux-git` | compila el último `master` con cargo |

Ambos proporcionan y entran en conflicto con `wallflux`. Cualquiera de los dos instala:

| Ruta | Contenido |
|---|---|
| `/usr/bin/wallflux` | CLI y demonio (un único ejecutable) |
| `/usr/lib/systemd/user/wallflux.service` | unidad de usuario (instalada, **no** habilitada) |
| `/usr/share/wallflux/templates/` | los ejemplos de plantillas por defecto |
| `/usr/share/doc/wallflux/config.toml.example` | referencia comentada; nunca sobrescribe tu configuración |
| `/usr/share/doc/wallflux/`, `/usr/share/licenses/wallflux/` | documentación y licencia MIT |

:::note
Dependencias opcionales: `mpvpaper` (fondos animados), `ffmpeg` (primer fotograma
de un vídeo para la paleta), `hyprland` (repintados al cambiar de espacio de
trabajo) y el cargador Vulkan más un controlador como `vulkan-radeon`,
`vulkan-intel` o `vulkan-nouveau` (aceleración por hardware, en `optdepends`).
Si falta una herramienta solo se desactiva ese paso o se vuelve a CPU y se
informa; las excepciones son una selección explícita
`graphics.backend = "gpu"`, que falla al arrancar si Vulkan no está disponible, y
una asignación animada, que requiere `mpvpaper`.
:::

:::caution
El paquete es dueño de `/usr/bin`. Si antes enlazaste una compilación de desarrollo
en `~/.local/bin` (`ln -s ~/Projects/Wallflux/target/release/wallflux{,d} …`),
elimina esos enlaces: `~/.local/bin` aparece primero en `PATH`, así que ocultan el
paquete y fijan tu sesión a lo que haya en `target/release`.
:::

Desinstalar el paquete deja intacto todo lo que Wallflux escribió en tu directorio
personal (`palette.json`, los archivos de asignación, las plantillas renderizadas y
tus copias de plantillas). Borra `~/.config/wallflux/` y `~/.cache/wallflux/` si
quieres eliminarlo.

### Compilar el paquete localmente

`packaging/release.sh` produce el archivo precompilado que consume `wallflux-bin`
y actualiza su suma de comprobación y ambos archivos `.SRCINFO`; la etiqueta debe
existir antes (`--dev` compila desde el árbol de trabajo para la CI). La CI
ejecuta `makepkg` para ambos paquetes en cada push.

## Desde el código fuente

Requisitos: Rust **1.88+**. No se enlaza ninguna biblioteca de Wayland ni Vulkan del
sistema en tiempo de compilación: `wayland-client` usa su backend puro en Rust y
el backend GPU (`ash`) carga `libvulkan.so.1` dinámicamente en tiempo de
ejecución, así que la característica `live` solo necesita libc/libgcc en tiempo de
ejecución (más un cargador y controlador Vulkan para la aceleración GPU; sin
Vulkan, `auto` vuelve a CPU).

```bash
cargo build --workspace                     # único ejecutable, modo degradado
cargo build -p wallflux --features live     # + backends layer-shell y GPU en vivo
cargo build -p wallflux --features gpu      # + renderizador GPU solo (sin cabecera)
cargo test --workspace --all-features       # también compila los backends live/GPU
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo fmt --all --check
```

Ejecuta la compilación de desarrollo desde el checkout en lugar de ponerla en `PATH`:

```bash
./target/release/wallflux daemon run
./target/release/wallflux set ~/walls/hero.jpg
```

`wallflux daemon run` inicia el demonio desde el mismo ejecutable, así que la CLI
y el demonio provienen siempre de la misma compilación. Para una instalación sin paquete
de los datos de plantillas, `WALLFLUX_SYSTEM_TEMPLATES_DIR` apunta el catálogo a
cualquier directorio; `/usr/local/share` ya está en el `$XDG_DATA_DIRS` por defecto.

## Primera ejecución

Continúa con el [inicio rápido](../quick-start/): inicia el demonio, pinta un fondo
de pantalla y renderiza una primera plantilla.

Una configuración nueva no tiene entradas `[templates.<name>]`;
`packaging/config.toml.example` es una referencia comentada con un bloque de
ejemplo por cada tecnología de escritorio. Wallflux no añade entradas por su
cuenta: un archivo solo se escribe si lo declaras.

## Ejecutar el demonio como servicio de usuario

```bash
systemctl --user enable --now wallflux.service
systemctl --user status wallflux.service
journalctl --user -u wallflux.service -f
systemctl --user stop wallflux.service
systemctl --user disable wallflux.service
```

La unidad es `PartOf=graphical-session.target` y la inicia ese objetivo. Un
compositor lanzado desde una TTY no pone su entorno en el gestor de usuario, así que
importa las variables una vez por sesión

```bash
systemctl --user import-environment WAYLAND_DISPLAY HYPRLAND_INSTANCE_SIGNATURE
```

o inicia el demonio desde el autostart del propio compositor
(`exec-once = wallflux daemon run`), donde esas variables ya están definidas.
`wallflux daemon run` vuelve cuando el demonio informa de que está listo (tras
la paleta inicial y el primer pintado, con un límite de 10 s); la unidad usa
`/usr/bin/wallflux __daemon --foreground` para que systemd supervise directamente
el proceso demonio. Ejecuta uno u otro, no ambos: la segunda instancia termina con
«another daemon owns …».

Un compositor que no sea Hyprland también funciona: las asignaciones, las paletas,
las plantillas y la exportación JSON no se ven afectadas. El seguimiento de
espacios de trabajo y el backend de píxeles en vivo son específicos de
Hyprland/wlroots.
