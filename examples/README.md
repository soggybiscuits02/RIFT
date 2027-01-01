# Examples

Start with [Get started](../README.md#get-started) in the root README.
Then read these examples, smallest first. Every file here is runnable
(`rift run`, `rift test`) and kept canonical (`rift fmt` clean).

| Example | What it shows |
| :--- | :--- |
| [`hello.rf`](hello.rf) | A `main` that prints, and an inline `test` next to the code |
| [`contracts.rf`](contracts.rf) | Refined types (`Port`), `req`/`ens` contracts, `@verify`, and a `prop` test |
| [`admin.rf`](admin.rf) | `std/{fs,json}`, `req` guards, optional returns, and hermetic `FS.mock` scopes |
| [`total_above.rf`](total_above.rf) | Decoding a JSON list of structs, filtering, and summing under an `FS.mock` |
| [`derive.rf`](derive.rf) | `@derive(Eq, Hash, Json, Cli)` code generation and round-trips |
| [`par.rf`](par.rf) | `Mutex[T, @lvl(N)]`, deterministic `par`, and a `verify` over interleavings |
| [`async.rf`](async.rf) | `async fn`, `Task[T]` polling, and `await` as a statement |

```sh
rift run examples/hello.rf
rift test examples/
```

For the agent-side view of the same surface — symbol-level editing,
verified patches, daemon/MCP driving — see
[skills/rift/SKILL.md](../skills/rift/SKILL.md) and
[docs/guide/editing-loop.md](../docs/guide/editing-loop.md).
