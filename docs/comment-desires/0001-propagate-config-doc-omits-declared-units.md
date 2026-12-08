# `propagate_config` doc omits declared units

- **Site** — `apps/golemd/src/foreman.rs:Foreman::propagate_config` (doc comment).
- **Missing knowledge** — The doc says that every changed file under a unit directory restarts its unit at the end of the apply. A unit that the same leaf declares is now not restarted here. The leaf restarts it, inside its failure domain and rollback. The doc is stale.
- **Why code cannot carry it** — The filter on `handled_in_unit` (`declared_services_by_leaf`) shows which units are dropped. It does not show the reason: the failure domain and rollback of the leaf.
- **Source** — `docs/adr/0063-a-declared-unit-restarts-inside-its-units-failure-domain.md`, Decision.
