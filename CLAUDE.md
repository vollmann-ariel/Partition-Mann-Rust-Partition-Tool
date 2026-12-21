## Compilar y probar

- `cargo build --release` deja el ejecutable en `target\release\partition_mann.exe`. Con un `partition_mann.exe` abierto el enlazado falla: pedirle al usuario que lo cierre.
- `cargo test` corre las pruebas unitarias; ninguna escribe en un disco.
- `cargo run -- --simulate` recorre «Aplicar» completo y comprueba cada operación contra los discos reales sin escribir nada. Es la forma de probar «Aplicar» a mano.
- Sin administrador la app abre en solo lectura. Una ventana elevada no recibe clics ni teclas sintéticos (UIPI): solo se puede capturar.

## Discos reales

Toda escritura de prueba sigue estas reglas:

- **Disco nombrado.** Se escribe solo en el disco que el usuario nombró en la conversación actual. Antes de cada escritura se vuelve a comprobar su número, nombre y número de serie y que está en línea (la prueba que exige un disco vacío comprueba también que no tiene particiones). Los demás discos (el de Windows y los de datos) no se tocan. Si el disco ya tiene particiones, que el usuario lo nombrara cuando estaba vacío no basta: pedirle su aprobación expresa para esa prueba antes de lanzarla.
- **Seis pruebas automáticas escriben.** `src/real_disk_test.rs` (`#[ignore]`) es el único código de pruebas que borra particiones (solo las que él mismo creó) y devuelve el estilo de la tabla. `real_disk_create_format_and_cleanup` exige un disco vacío. `real_disk_delete_named_logical_partitions` elimina las lógicas que el usuario indicó (`PM_REAL_LOGICALS`, pares `offset:letra`, todas las lógicas del disco MBR) y no toca el resto. `real_disk_delete_logical_partitions` exige un disco vacío: lo pasa a MBR, crea con `diskpart` (solo ahí se usa, para crear y formatear) una primaria y una extendida con tres lógicas, las elimina con `apply::run_queue` y deja el disco vacío con su estilo original; al salir borra todas las particiones del disco, que comprobó vacío al empezar. `real_disk_initialize_empty_disk` exige un disco vacío e inicializado: lo pasa al otro estilo (MBR/GPT) y de vuelta con `apply::run_queue` y lo deja vacío con su estilo original (borra solo la partición reservada que Windows añade al pasar a GPT). `real_disk_delete_named_partition` elimina la única partición del disco que el usuario indicó (`PM_REAL_PART_OFFSET` y `PM_REAL_PART_LETTER`). `real_disk_stacked_changes_and_delete` trabaja dentro de un hueco libre de un disco GPT aunque tenga otras particiones (todas sus operaciones caen dentro del hueco y al terminar lo que había debe quedar idéntico) y aplica la cola con `apply::run_queue`, el mismo código que el botón «Aplicar». Se lanzan elevadas con las variables `PM_REAL_DISK`, `PM_REAL_DISK_NAME` y `PM_REAL_DISK_SERIAL` y la orden `cargo test real_disk -- --ignored --nocapture --test-threads=1`. El nombre y la serie se piden al usuario o se leen con `Get-Disk`; el repositorio es público y no los guarda.
- **La app crea, formatea, etiqueta y elimina.** Los scripts de `src/ops.rs` crean particiones, formatean, cambian etiqueta, letra y estilo de un disco vacío (`CREATE_SCRIPT` al crear y `STYLE_SCRIPT` en «Inicializar a GPT/MBR») y eliminan una partición. `DELETE_SCRIPT` es el único con `Remove-Partition` (nunca en el disco de Windows ni sobre particiones de sistema o de arranque) y limpiar discos queda fuera de la app: tests vigilan que ningún otro script borre ni limpie. Los valores del usuario viajan por variables de entorno, nunca dentro del texto del script.
- **UAC.** Cada ejecución elevada necesita que el usuario apruebe el aviso de Windows: avisarle antes de lanzarla. En `Start-Process -ArgumentList` las rutas con espacios van entrecomilladas.
- **Después de cada prueba real**, comprobar en solo lectura que el disco de prueba quedó como estaba y que los demás no cambiaron.
- «Aplicar» y «Aplicar ahora» se pulsan solo con `--simulate`.
- Las peculiaridades de Windows ya comprobadas (etiquetas FAT y exFAT de 11 caracteres, partición reservada de 16 MiB al pasar un disco vacío a GPT, JSON en PowerShell 5.1, letra NUL de una partición sin letra) están comentadas junto al código que las maneja: `validate_label`, `check_done`, `FIND_PARTITION` y `CREATE_SCRIPT` en `src/ops.rs`, y `GPT_RESERVED` en `src/plan.rs`. Leerlas antes de tocar etiquetas, estilos de tabla o los scripts de creación y eliminación.

## Agent skills

### Issue tracker

Issues en GitHub Issues (con `gh`, que todavía no está instalado; el remoto `origin` ya está configurado). Ver `docs/agents/issue-tracker.md`.

### Triage labels

Etiquetas por defecto: needs-triage, needs-info, ready-for-agent, ready-for-human, wontfix. Ver `docs/agents/triage-labels.md`.

### Domain docs

Contexto único: un `GLOSSARY.md` y `docs/adr/` en la raíz. Ver `docs/agents/domain.md`.
