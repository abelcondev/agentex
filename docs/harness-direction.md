# Rumbo del arnés de agentex

Acordado el 2026-12-10. Sustituye el plan de la épica #212 (#213–#221).

> Actualización (#272, 2026-12-13): agentex ya no tiene subagentes propios. Se quitaron el tool `agent` y `send_message`, los tipos Explore, general-purpose y reviewer, los agentes custom y de plugins, `/review`, los topes de subagentes (`[limits]`), el aislamiento en worktree y los modelos por agente (`[agents]`, Settings › Agents). En Claude Code delega Claude con su propio tool `Agent`; en los proveedores API no hay tool de subagente. El modelo es del chat y se cambia a mitad de sesión. Las filas de abajo sobre subagentes, reviewer, topes y aislamiento quedan como historia.

## Por qué cambiamos de rumbo

Hasta ahora fuimos sumando estructura alrededor del modelo: un orquestador "partner" que delega por obligación, roles fijos (Explore, Implementer, reviewer, consultant), un pipeline `/expert` copiado de ZCode y, en la épica #212, un clasificador FIX/CHANGE, un almacén de planes, un contrato para implementers y un verifier en subagente.

Las fuentes de Anthropic dicen que, para los modelos actuales, eso va en contra:

- **Unhobbling agent harnesses**: la estructura que ayudaba a modelos viejos ahora los limita. Claude Code quitó más del 80 % de su system prompt sin pérdida medible. Delegar por obligación sube el coste un 55 %, revisar en cada paso un 89 % y los rituales de verificación un 23 %, en todos los casos sin ganar precisión.
- **Prompting Claude Opus 5**: verifica su propio trabajo sin que se lo pidan. Hay que quitar instrucciones como "usa un subagente para verificar", porque provocan sobreverificación. Delega con facilidad, así que se le dice cuándo delegar y se ponen topes deterministas.
- **When to fold subagents into the main loop**: un solo agente con skills y pocas herramientas suele ganar en calidad, coste y latencia a un equipo de especialistas. Los subagentes se justifican por contexto (inflado, trabajo paralelo con contexto fresco), no por rol. Los límites duros van en el arnés y las aprobaciones en herramientas.
- **How the Claude Code team thinks about verification**: lo que funciona es ejecutar el cambio (E2E, una skill `verify`) y lanzar las comprobaciones baratas (tests, build, lint) al terminar, con un hook o `/goal`. A las 3 rondas fallidas se para y se pregunta al humano. Un solo reviewer bien afinado (`REVIEW.md`, leído de la rama base). Las reglas salen de fallos reales y se podan.
- **Prompting best practices**: explicar el porqué en vez de reglas en mayúsculas. El modelo generaliza a partir de la explicación.

Conclusión: el camino es **un bucle principal fuerte con contexto progresivo, límites en el arnés y verificación ejecutable**, no un organigrama de agentes ni un proceso fijo en el prompt.

## Principios

1. **Un agente por defecto.** Delega solo trabajo grande, independiente y paralelizable, o que inflaría su contexto. Nunca para verificarse a sí mismo.
2. **Objetivo, porqué y criterio de terminado** en lugar de pasos fijos. Cada regla que quede dice cuándo aplica y por qué.
3. **Los límites viven en el arnés, no en el prompt:** concurrencia y profundidad de subagentes, presupuesto, permisos, aprobaciones.
4. **Verificar ejecutando:** tests, build, lint y la skill `verify`, con un máximo de 3 rondas y después al humano.
5. **Contexto progresivo:** skills y herramientas que se cargan cuando hacen falta. El system prompt es corto y estable, para la caché.
6. **Medir antes de cambiar:** evals pequeñas, cambiar una cosa cada vez y quedarse con lo que aguanta.
7. **Señales reales:** el modelo ve el tiempo transcurrido y el contexto restante.

## Qué tenemos hoy y qué pasa con cada pieza

| Pieza | Hoy | Decisión propuesta |
|---|---|---|
| `BASE` (prompt.rs) | Corto, razonable | Mantener; quitar "verifica con tests" para Claude (lo hace solo); reescribir reglas con su porqué |
| `PARTNER` (prompt.rs) | Obliga a delegar implementación, a pasar el reviewer y a consultar al consultant | Reescribir: juicio y recomendación sí; delegación con la guía de Opus 5; sin reviewer ni consultant obligatorios; si discrepa lo dice en una frase y sigue, salvo que la diferencia sea material |
| Explore | Prompt lleno de CRITICAL/STRICTLY | Mantener el tipo (es contexto aislado, caso legítimo); prompt corto; el solo-lectura ya lo imponen las herramientas |
| general-purpose | Implementer por defecto | Mantener como subagente genérico; deja de ser "el implementer" |
| reviewer | Obligatorio tras trabajo no trivial | Pasa a revisión a demanda (`/review`), un solo reviewer, guiado por `REVIEW.md` de la rama base |
| consultant | Obligatorio en decisiones caras | Quitar del built-in |
| `/expert` (expert.rs, ~1500 líneas) | Pipeline fijo clarify→decompose→execute→critic | Retirar (proceso fijo puro) |
| `/workflow` (workflow.rs) | Script de orquestación escrito por el modelo, opt-in | Retirado en #269, con las herramientas de control de sesiones (`create_session`, `wait_sessions`…): solo quedan los subagentes nativos |
| Stop hooks (hooks.rs) | Existen, con tope | Base para las comprobaciones baratas al terminar |
| Skills | Existen | Base del contexto progresivo y de `verify` |
| Plan mode + `exit_plan_mode` | Aprobación del plan | Es la aprobación obligatoria que se queda; mejorar su tarjeta si hace falta |
| Topes de subagentes | No hay | Añadir |
| Aislamiento en worktree para subagentes | No hay | Añadir como opción del tool `agent` (`isolation: worktree`) |
| Motor Claude Code | Su preset + `PARTNER` añadido | Añadir solo lo imprescindible; pasar los topes por `CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS` / `..._SPAWN_DEPTH` |

## Épica #212: qué sobrevive

| Issue | Destino |
|---|---|
| #212 épica | Cerrar; la sustituye una épica nueva con este plan |
| #213 change store y tools | Cerrar. El plan vive en plan mode y en git; no hace falta un almacén propio |
| #214 prompt del orquestador | Reescribir como "dieta de prompt" (Fase 1) |
| #215 tarjeta de aprobación y estados | Reducir a mejorar la aprobación de plan mode, si hace falta |
| #216 worktrees aislados | Se queda, como `isolation: worktree` en el tool `agent` (Fase 3) |
| #217 contrato del implementer | Cerrar. El reporte final del subagente basta; ya hay hand-back |
| #218 verifier | Reescribir como verificación ejecutable: Stop hook + `verify` + 3 rondas (Fase 4) |
| #219 roadmap en la app | Cerrar |
| #220 specs y borrador de PR | Cerrar o aparcar |
| #221 espejo en GitHub | Cerrar |

## Plan por fases

Cada fase se mide contra la Fase 0 antes de fusionarla.

**Fase 0. Evals de base.** Unas 10 tareas reales de este repo (bug, feature pequeña, refactor, investigación, una que pide no actuar), con un criterio de éxito comprobable. Se lanzan con los dos motores (Claude Code y DeepSeek), cada tarea 2 veces. Métricas: éxito, coste, tokens de salida, tiempo, % de caché y número de subagentes lanzados. Sin esto no sabremos si quitar estructura ayuda o rompe, sobre todo con DeepSeek.

**Fase 1. Dieta de prompt.** Reescribir `PARTNER` y las reglas de `BASE` con su porqué. Quitar la delegación, el reviewer y el consultant obligatorios. Añadir la guía de delegación de Opus 5, la de alcance ("entrega lo pedido; si ves algo mejor dilo en una frase y sigue") y la cadencia de avisos al usuario. Limpiar las palabras de énfasis (Explore). El system prompt sigue idéntico entre sesiones, por la caché.

**Fase 2. Límites en el arnés.** Topes configurables de subagentes concurrentes, profundidad y presupuesto por turno, aplicados en el tool `agent`. En el motor Claude Code se pasan por sus variables de entorno. Recordatorios con el tiempo transcurrido y el contexto restante, y aviso de compactación automática para que no corte el trabajo antes de tiempo.

**Fase 3. Paralelismo seguro.** `isolation: worktree` en el tool `agent`: worktree propio desde HEAD, que se borra si no hubo cambios. El panel de Tasks muestra la rama.

**Fase 4. Verificación ejecutable.** Convención de skill `verify` por proyecto (cómo arrancar y probar la app) y un Stop hook por defecto que lanza las comprobaciones baratas declaradas por el proyecto. Si fallan, el modelo sigue, con un máximo de 3 rondas, y luego para y pregunta. `/review` con un solo reviewer y `REVIEW.md` leído de la rama base.

**Fase 5. Retirar lo que sobra.** Quitar `/expert` y el consultant built-in.

**Fase 6, solo si las evals lo piden. Ajuste por modelo.** Si DeepSeek empeora con el prompt ligero, añadir un bloque de guía extra solo para modelos que no son Claude, medido. No se vuelve a la estructura por defecto.

## Lo que no cambia

- El humano habla con cada chat directamente (una tarea por chat, abierta con New task in worktree); panel de Tasks; subagentes en segundo plano.
- Mezclar modelos por agente sigue siendo posible con agentes custom (`model:`); deja de ser un reparto obligado.
- Plan mode y permisos: las aprobaciones obligatorias se quedan.
- La disciplina de caché: system prompt y tools idénticos; lo que varía va en reminders.

## Decisiones

- Partner: si discrepa lo dice en una frase y sigue, salvo diferencia material; ya no espera respuesta antes de cada cambio. — Abel, 2026-12-10
- `/expert` se retira del todo. — Abel, 2026-12-10
- El consultant se quita de los tipos built-in. — Abel, 2026-12-10
- La épica #212 se cierra según la tabla y se abre una épica nueva con estas fases. — Abel, 2026-12-10
- Se retira la capa de orquestación (control de sesiones entre chats, `/workflow` y `/dwf`, el arm e2 de las evals): costaba seguirla en la práctica. Cada tarea se abre con New task in worktree y se habla con ese chat; la única delegación que queda es el tool `agent` nativo, igual en todos los motores y modelos (#269). — Abel, 2026-12-13
