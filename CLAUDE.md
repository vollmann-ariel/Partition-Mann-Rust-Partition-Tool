## Compilar y probar

- `cargo build --release` deja el ejecutable en `target\release\partition_mann.exe`. Con un `partition_mann.exe` abierto el enlazado falla: pedirle al usuario que lo cierre.
- `cargo test` corre las pruebas unitarias; ninguna escribe en un disco.
- `cargo run -- --simulate` recorre «Aplicar» completo y comprueba cada operación contra los discos reales sin escribir nada. Es la forma de probar «Aplicar» a mano.
- Sin administrador la app abre en solo lectura. Una ventana elevada no recibe clics ni teclas sintéticos (UIPI): solo se puede capturar.

## Discos reales

Toda escritura de prueba sigue estas reglas:

- **Disco nombrado.** Se escribe solo en el disco que el usuario nombró en la conversación actual. Antes de cada escritura se vuelve a comprobar su número, nombre y número de serie, que está en línea y que no tiene particiones. Los demás discos (el de Windows y los de datos) no se tocan.
- **Una sola prueba automática escribe.** `src/real_disk_test.rs` (`#[ignore]`) es el único código que borra particiones (solo las que él mismo creó) y devuelve el estilo de la tabla. Se lanza elevada con las variables `PM_REAL_DISK`, `PM_REAL_DISK_NAME` y `PM_REAL_DISK_SERIAL` y la orden `cargo test real_disk -- --ignored --nocapture --test-threads=1`. El nombre y la serie se piden al usuario o se leen con `Get-Disk`; el repositorio es público y no los guarda.
- **La app crea, formatea y etiqueta.** Los scripts de `src/ops.rs` crean particiones, formatean y cambian etiqueta, letra y estilo de un disco vacío. Borrar particiones y limpiar discos quedan fuera de la app (un test vigila el script de creación). Los valores del usuario viajan por variables de entorno, nunca dentro del texto del script.
- **UAC.** Cada ejecución elevada necesita que el usuario apruebe el aviso de Windows: avisarle antes de lanzarla. En `Start-Process -ArgumentList` las rutas con espacios van entrecomilladas.
- **Después de cada prueba real**, comprobar en solo lectura que el disco de prueba quedó como estaba y que los demás no cambiaron.
- «Aplicar» y «Aplicar ahora» se pulsan solo con `--simulate`.
- Las peculiaridades de Windows ya comprobadas (etiquetas FAT y exFAT de 11 caracteres, partición reservada de 16 MiB al pasar un disco vacío a GPT, JSON en PowerShell 5.1) están comentadas junto al código que las maneja: `validate_label`, `check_done` y `CREATE_SCRIPT` en `src/ops.rs`, y `GPT_RESERVED` en `src/plan.rs`. Leerlas antes de tocar etiquetas, estilos de tabla o el script de creación.

## Agent skills

### Issue tracker

Issues en GitHub Issues (con `gh`, que todavía no está instalado; el remoto `origin` ya está configurado). Ver `docs/agents/issue-tracker.md`.

### Triage labels

Etiquetas por defecto: needs-triage, needs-info, ready-for-agent, ready-for-human, wontfix. Ver `docs/agents/triage-labels.md`.

### Domain docs

Contexto único: un `GLOSSARY.md` y `docs/adr/` en la raíz. Ver `docs/agents/domain.md`.
