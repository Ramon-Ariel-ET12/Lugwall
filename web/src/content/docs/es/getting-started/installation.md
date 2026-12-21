---
title: Instalación
description: Instala Lugwall desde el AUR o compila el único ejecutable desde el código fuente.
---

Lugwall distribuye un único ejecutable, `lugwall`, que proporciona la CLI y el
proceso demonio en segundo plano. Instala uno de los paquetes del AUR o compílalo
desde el código fuente.

## Arch Linux

Dos paquetes del AUR se construyen desde este repositorio; elige uno:

| Paquete | Qué instala |
|---|---|
| `lugwall-bin` | ejecutable precompilado de la versión publicada (no necesita Rust) |
| `lugwall-git` | compila el último `master` con cargo |

Ambos proporcionan y entran en conflicto con `lugwall`. Cualquiera de los dos instala:

| Ruta | Contenido |
|---|---|
| `/usr/bin/lugwall` | CLI y demonio (un único ejecutable) |
| `/usr/lib/systemd/user/lugwall.service` | unidad de usuario (instalada, **no** habilitada) |
| `/usr/share/lugwall/templates/` | los ejemplos de plantillas por defecto |
| `/usr/share/doc/lugwall/config.toml.example` | referencia comentada; nunca sobrescribe tu configuración |
| `/usr/share/doc/lugwall/`, `/usr/share/licenses/lugwall/` | documentación y licencia MIT |

:::note
`ffmpeg` es una dependencia de ejecución: los fondos GIF y de vídeo se decodifican
nativamente con bibliotecas de FFmpeg cargadas de forma perezosa dentro del
demonio y descargadas al cerrarse el último decodificador; no se usa `mpvpaper`
ni ningún proceso reproductor externo. Los archivos MP4/MOV/M4V usan el
demuxer propio de tablas de muestras de Lugwall, así que `libavformat` solo se
carga para otros contenedores. Dependencias opcionales: `hyprland` (repintados
al cambiar de espacio de trabajo) y el cargador Vulkan más un controlador como
`vulkan-radeon`, `vulkan-intel` o `vulkan-nouveau` para aceleración por hardware
con `graphics.backend = "gpu"` explícito (`auto` se queda en la ruta CPU
ligera). Si falta un controlador Vulkan, una selección explícita `gpu` falla al
arrancar.
:::

:::caution
El paquete es dueño de `/usr/bin`. Si antes enlazaste una compilación de desarrollo
en `~/.local/bin` (`ln -s ~/Projects/Lugwall/target/release/lugwall{,d} …`),
elimina esos enlaces: `~/.local/bin` aparece primero en `PATH`, así que ocultan el
paquete y fijan tu sesión a lo que haya en `target/release`.
:::

Desinstalar el paquete deja intacto todo lo que Lugwall escribió en tu directorio
personal (`palette.json`, los archivos de asignación, las plantillas renderizadas y
tus copias de plantillas). Borra `~/.config/lugwall/` y `~/.cache/lugwall/` si
quieres eliminarlo.

### Compilar el paquete localmente

`packaging/release.sh` produce el archivo precompilado que consume `lugwall-bin`
y actualiza su suma de comprobación y ambos archivos `.SRCINFO`; la etiqueta debe
existir antes (`--dev` compila desde el árbol de trabajo para la CI). La CI
ejecuta `makepkg` para ambos paquetes en cada push.

## Desde el código fuente

Requisitos: Rust **1.88+**, `pkg-config` y las bibliotecas de desarrollo de
FFmpeg (`libavformat`, `libavcodec`, `libavutil`, `libswscale`); la decodificación
nativa de GIF/vídeo solo las usa para cabeceras (las bibliotecas se abren con
`dlopen` en tiempo de ejecución y se descargan al parar la reproducción). En Arch
instala `ffmpeg`; en Debian/Ubuntu instala `libavformat-dev libavcodec-dev
libavutil-dev libswscale-dev`. No se enlaza ninguna biblioteca de Wayland ni
Vulkan del sistema en tiempo de compilación: `wayland-client` usa su backend puro
en Rust y el backend GPU (`ash`) carga `libvulkan.so.1` dinámicamente en tiempo
de ejecución, así que en ejecución se necesita libc/libgcc más `ffmpeg` y,
opcionalmente, un cargador y controlador Vulkan para aceleración GPU explícita;
`auto` se queda en CPU.

```bash
cargo build --workspace                        # único ejecutable, modo degradado
cargo build -p lugwall --features live         # + layer-shell en vivo, presentación CPU
cargo build -p lugwall --features live,gpu     # + renderizador GPU (compilación empaquetada)
cargo build -p lugwall --features gpu          # + renderizador GPU solo (sin cabecera)
cargo test --workspace --all-features          # también compila los backends live/GPU
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo fmt --all --check
```

Ejecuta la compilación de desarrollo desde el checkout en lugar de ponerla en `PATH`:

```bash
./target/release/lugwall daemon run
./target/release/lugwall set ~/walls/hero.jpg
```

`lugwall daemon run` inicia el demonio desde el mismo ejecutable, así que la CLI
y el demonio provienen siempre de la misma compilación. Para una instalación sin paquete
de los datos de plantillas, `LUGWALL_SYSTEM_TEMPLATES_DIR` apunta el catálogo a
cualquier directorio; `/usr/local/share` ya está en el `$XDG_DATA_DIRS` por defecto.

## Primera ejecución

Continúa con el [inicio rápido](../quick-start/): inicia el demonio, pinta un fondo
de pantalla y renderiza una primera plantilla.

Una configuración nueva no tiene entradas `[templates.<name>]`;
`packaging/config.toml.example` es una referencia comentada con un bloque de
ejemplo por cada tecnología de escritorio. Lugwall no añade entradas por su
cuenta: un archivo solo se escribe si lo declaras.

## Ejecutar el demonio como servicio de usuario

```bash
systemctl --user enable --now lugwall.service
systemctl --user status lugwall.service
journalctl --user -u lugwall.service -f
systemctl --user stop lugwall.service
systemctl --user disable lugwall.service
```

La unidad es `PartOf=graphical-session.target` y la inicia ese objetivo. Un
compositor lanzado desde una TTY no pone su entorno en el gestor de usuario, así que
importa las variables una vez por sesión

```bash
systemctl --user import-environment WAYLAND_DISPLAY HYPRLAND_INSTANCE_SIGNATURE
```

o inicia el demonio desde el autostart del propio compositor
(`exec-once = lugwall daemon run`), donde esas variables ya están definidas.
`lugwall daemon run` vuelve cuando el demonio informa de que está listo (tras
la paleta inicial y el primer pintado, con un límite de 10 s); la unidad usa
`/usr/bin/lugwall __daemon --foreground` para que systemd supervise directamente
el proceso demonio. Ejecuta uno u otro, no ambos: la segunda instancia termina con
«another daemon owns …».

Un compositor que no sea Hyprland también funciona: las asignaciones, las paletas,
las plantillas y la exportación JSON no se ven afectadas. El seguimiento de
espacios de trabajo y el backend de píxeles en vivo son específicos de
Hyprland/wlroots.
