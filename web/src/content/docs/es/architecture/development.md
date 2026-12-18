---
title: Desarrollo
description: Compila, prueba y mide el workspace Rust, y entiende la CI y el empaquetado AUR.
---

Esta página cubre el trabajo sobre el código de Wallflux: la cadena de
herramientas, los comandos de compilación y prueba, los benchmarks y cómo se
producen los paquetes de Arch.

## Estructura del repositorio

```text
Cargo.toml               manifiesto del workspace (rust-version = 1.88)
Cargo.lock               lockfile versionado
crates/
  wallflux-core          configuración, rutas XDG, clasificación de medios
  wallflux-wallpaper     asignaciones, decodificación, transiciones, reproductor, layer-shell
  wallflux-gpu           renderizador Vulkan opcional (ash, cargado dinámicamente)
  wallflux-colors        extracción, paletas, JSON, caché, plantillas + catálogo
  wallflux               capa de aplicación: flujo, demonio, IPC, CLI
assets/templates/        17 ejemplos de plantillas por defecto
packaging/
  config.toml.example    referencia de configuración totalmente comentada
  wallflux.service       unidad de usuario de systemd
  release.sh             construye el archivo de publicación wallflux-bin
  aur/{wallflux-bin,wallflux-git}/
docs/                    documentación del código fuente para colaboradores (Markdown)
web/                     sitio de documentación de versiones (este sitio)
CHANGELOG.md             fuente de verdad del registro de cambios
```

La dirección de dependencias es en un solo sentido: los motores dependen de
`wallflux-core`, la capa de aplicación enlaza ambos motores y solo
`wallflux-wallpaper` usa el crate opcional `wallflux-gpu`. Consulta
[Visión general del sistema](../overview/) y
[Decisiones de diseño](../decisions/).

## Cadena de herramientas y características de compilación

Requisitos:

- Rust **1.88+** (la MSRV se comprueba en la CI).
- No se necesitan bibliotecas de desarrollo de Wayland ni Vulkan del sistema en
  tiempo de compilación: `wayland-client` es Rust puro y `ash` carga
  `libvulkan.so.1` en tiempo de ejecución.

Características del crate `wallflux`:

| Característica | Compila | Uso |
|---|---|---|
| por defecto | un único ejecutable `wallflux` | asignaciones, paletas, plantillas; sin salida al compositor |
| `live` | backend layer-shell y soporte GPU | compilaciones empaquetadas y uso Wayland en vivo |
| `gpu` | renderizado GPU y lectura de vuelta sin cabecera | compilaciones solo GPU y pruebas |

```bash
cargo build --workspace                     # único ejecutable, modo degradado
cargo build -p wallflux --features live     # + backends layer-shell y GPU en vivo
cargo build -p wallflux --features gpu      # + renderizador GPU solo (sin cabecera)
```

Una compilación sin `live` sigue guardando asignaciones, generando paletas,
exportando `palette.json` y renderizando plantillas; solo los píxeles no llegan a
la pantalla. La guía en tiempo de ejecución está en
[Instalación](../../getting-started/installation/).

## Pruebas y linting

Ejecuta las mismas comprobaciones que la CI antes de abrir un cambio:

```bash
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace
cargo test --locked -p wallflux-colors --test shipped_templates
cargo test --locked --workspace --all-features
cargo build --workspace --release --locked
```

La suite es hermética: las pruebas usan raíces temporales de `HOME`/XDG, un
`PATH` simulado y un socket de compositor falso, así que no necesitan compositor
ni red. Lo más destacado:

- `crates/wallflux-colors/tests/shipped_templates.rs` renderiza cada archivo de
  `assets/templates/` contra una paleta real y valida el ejemplo JSON, así que
  una plantilla por defecto rota hace fallar la CI.
- `crates/wallflux-wallpaper/tests/gpu_correctness.rs` y `engine_graphics.rs`
  comparan el escalado y todos los efectos de transición entre CPU y GPU, y el
  comportamiento de respaldo; las pruebas condicionadas al hardware se omiten
  limpiamente cuando no hay una GPU física.
- `crates/wallflux-gpu/tests/smoke.rs` cubre el envoltorio Vulkan (carga,
  selección de dispositivo, ciclo de vida de recursos) en un entorno sin
  cabecera.
- `crates/wallflux/tests/integration.rs` ejercita la cadena del demonio, el orden
  de IPC, la persistencia del estado y la CLI.

La CI (`.github/workflows/ci.yml`) ejecuta formato, las dos configuraciones de
clippy, las pruebas anteriores, la comprobación de MSRV 1.88,
`spirv-val --target-env vulkan1.1` sobre el shader generado, `cargo-deny` con
`deny.toml` y `makepkg` para ambos paquetes del AUR en cada push y pull request.

## Benchmarks y pruebas en vivo

Los benchmarks y la comprobación GPU en vivo son ejemplos del workspace:

```bash
cargo run --release -p wallflux-wallpaper --features live,gpu --example graphics_bench
cargo run --release -p wallflux-wallpaper --example transition_bench
cargo run --release -p wallflux-colors --example palette_bench
```

`graphics_bench` requiere `--features gpu` (usa `transition_bench` para un
benchmark de solo CPU). `live_gpu_smoke` pinta todas las transiciones en una
salida real y afirma que la presentación DMA-BUF por GPU está activa:

```bash
cargo run --release -p wallflux-wallpaper --features live,gpu --example live_gpu_smoke -- DP-1
```

Necesita un compositor en ejecución y un monitor real; la suite hermética no
cubre los píxeles físicos en pantalla.

## Empaquetado

Dos paquetes del AUR se construyen desde este repositorio. Ambos proporcionan y
entran en conflicto con `wallflux`.

### `wallflux-bin`

`packaging/release.sh` construye el archivo precompilado que consume
`wallflux-bin`:

- Una versión etiquetada exige un árbol de trabajo limpio y una etiqueta
  `v<version>` existente; compila desde esa etiqueta.
- `packaging/release.sh --dev` compila desde el checkout actual para las pruebas
  de humo de la CI sin etiqueta.
- El árbol `/usr` preparado contiene `bin/wallflux`,
  `lib/systemd/user/wallflux.service`, `share/licenses/wallflux/LICENSE-MIT`,
  `share/doc/wallflux/` (README, `config.toml.example`, fuentes de documentación
  y `CHANGELOG.md`) y `share/wallflux/templates/`.
- El script verifica la estructura del archivo y `--version` del binario, y
  después actualiza la suma de comprobación de `wallflux-bin` y ambos archivos
  `.SRCINFO`.

El `sha256sums` del paquete es `SKIP` para una versión sin publicar; publicar el
archivo de una etiqueta lo completa. El trabajo release-assets de la CI compara
el archivo publicado con la suma del PKGBUILD y comprueba que la etiqueta y el
commit tienen el mismo código fuente fuera de `packaging/`.

### `wallflux-git`

`packaging/aur/wallflux-git/PKGBUILD` compila `master` con
`cargo build --release --locked -p wallflux --features live`, ejecuta las pruebas
del workspace e instala la misma estructura (binario, licencia, ejemplo de
configuración, unidad, documentación y plantillas). Su `pkgver()` recurre a
`r<count>.g<short-sha>` cuando no hay una etiqueta alcanzable.

### Unidad de usuario de systemd

`packaging/wallflux.service` se instala pero **no se habilita** en ninguno de los
dos paquetes. Es `PartOf=graphical-session.target`, pasa `WAYLAND_DISPLAY`,
`HYPRLAND_INSTANCE_SIGNATURE` y `XDG_RUNTIME_DIR` desde el gestor de usuario y
ejecuta:

```ini
ExecStart=/usr/bin/wallflux __daemon --foreground
```

No ejecutes la unidad y `wallflux daemon run` a la vez; consulta
[Instalación](../../getting-started/installation/) para la importación de entorno
necesaria cuando el compositor arranca desde una TTY.

## Sitio de documentación

Este sitio de documentación de versiones es un proyecto Astro + Starlight en
`web/`, parte del workspace Bun de la raíz. Ejecuta los comandos desde la raíz
del repositorio:

```bash
bun install
bun run docs:dev       # servidor de desarrollo local
bun run docs:build     # sitio estático en web/dist/
bun run docs:preview   # sirve el sitio construido
```

La documentación del código fuente para colaboradores vive en `docs/`; no forma
parte del sitio de versiones.

La página inglesa del registro de cambios se genera desde `CHANGELOG.md` en la
raíz del repositorio antes de cada ejecución de dev/build; el registro en español
se mantiene como traducción. El contenido vive en `web/src/content/docs/` (inglés)
y `web/src/content/docs/es/` (español).
