# Comparisons

RIFT-vs-Blood head-to-head documents and receipts, measured same-runner in
CI (see [../README.md](../README.md) for the fairness contract).

| Document | Contents |
| :--- | :--- |
| [LATENCY.md](LATENCY.md) | Interpreter table + native-vs-native table (canonical runs 53106181347, vec row v3 53142863912) |
| [AGENT_LOOP.md](AGENT_LOOP.md) | Edit→check→test cycle, daemon RSS |
| [BLOOD.md](BLOOD.md) | Blood audit: what was measured, tier by tier |
| [BLOOD_WEAKPOINTS.md](BLOOD_WEAKPOINTS.md) | Blood weak-points audit (W1–W8) |
| [strategy.md](strategy.md) | Positioning: where 100× is real, and the moat |
| [RESULTS.md](RESULTS.md) | Historical local results (exploratory tier) |
| [AGENT_EVAL.md](AGENT_EVAL.md) | Scripted-editor agent eval (tooling differential) |
| [LLM_EVAL.md](LLM_EVAL.md) | Live-LLM eval harness notes |

Receipts: [`../latency_receipts.json`](../latency_receipts.json),
[`../agentloop_receipts.json`](../agentloop_receipts.json) (keys
`same_runner_ci`, `same_runner_ci_v2`, `same_runner_ci_v3`).

These documents mirror the sibling `rift-benchmarks` repository; paths
inside them (`bench/...`) refer to this repository's layout.
