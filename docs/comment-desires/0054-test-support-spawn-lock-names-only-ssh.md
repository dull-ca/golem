# The spawn lock comment in golemctl's test support names only ssh

- **Site** — `apps/golemctl/src/test_support.rs`: the comment on `ONE_SPAWN_AT_A_TIME`.
- **Missing knowledge** — The comment moved with the lock from `tunnel.rs`. It says that the lock exists because each test passes its fake ssh explicitly and the picked loopback port is shared. The `file_diff` tests now take the same lock to run a fake `difft`. Those tests use no port. The comment does not say why they take the lock, or whether they must.
- **Why code cannot carry it** — The names `one_spawn_at_a_time` and `fake_program` say what the helpers do. They do not say which shared resource the lock protects for each caller.
- **Source** — `apps/golemctl/src/tunnel.rs` (the ssh tests) and `apps/golemctl/src/file_diff.rs` (the difftastic tests).
