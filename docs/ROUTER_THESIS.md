# Router thesis

**Claim (to be measured, not assumed):** above a set of coding agents, the decisions that matter are routing decisions. Which agent, what effort, how much context, how strong the verification, who accepts. Each of them can be learned from *verified* outcomes, and each one has to show its own oracle gap or fall back to a fixed default.

## How this differs from an agent harness (OpenCode, Cline, Claude Code, Codex)

| | Agent harness | Intentocracy |
|---|---|---|
| Unit | one agent loop: model + tools + prompt | a control plane above several such loops |
| Who picks the model/agent | user config or a mode switch, fixed per session | a router, per task, from verified outcomes and cost |
| What "done" means | the agent says so, or the user looks | execution, verification and acceptance are separate columns with a recorded acceptance source |
| What is learned | nothing across tasks (memory/rules files at most) | merit per agent × bucket × risk, cost per *accepted* outcome, failure kinds |
| Role of an LLM | it does the work *and* decides how | the workers are LLMs; a separate decision model decides which worker, from measured evidence |

**The decisions are made by AI, two layers of it, and no human picks the agent:**
- **Decision model (Ollaya, `agentrouter.py`):** chooses the agent from the qualified pool. For each candidate it sees the measured evidence: p_accept, verified runs and expected cost. Its argmax is the decision (`agent_router.scope = "pool"`, the default).
- **Learned policy (`router.py`):** a Bayesian bandit (Thompson sampling over Beta merit from verified outcomes) builds that pool and is the fallback when the decision model is unavailable.
- **Control arm:** 20% of tasks, assigned deterministically by task id, keep the bandit's pick. The AI's oracle gap is therefore always measured against a live baseline rather than assumed.
- **Mode:** shadow records what the decision model would pick, and enforce applies it (`plane.set_mode(conn, "agent_router", "enforce", reason)`). A semantic judge's verdict is never merit evidence and never accepts high or critical work.

The defensible line: *in a harness, the working model also decides how it is run and reports its own success. In Intentocracy, a decision model chooses the worker from measured evidence, its choices are scored against a held-out baseline, and no single report is trusted, its own included.*

## Rules that keep the routers honest
1. **Every router earns its place.** It must show an oracle gap (`test_oracle_gap.py`, `docs/EVALUATION.md`); with no gap it becomes a fixed default, and the paper reports that.
2. **Learn layers separately and measure the interaction term.** The joint action space is too large to learn from samples.
3. **Nothing learns its own audit.** `gates.py` is rules: when to ask the human, the audit floor, which risks are routable.

## Acceptance authority router (`acceptrouter.py`)
Acceptance is the reward signal, so the router never learns *whether* to accept. It learns *who* may accept what the evidence left open:

| Authority | Chosen when |
|---|---|
| auto | score ≥ τ, where τ is certified on the audit sample, and it has the lowest expected cost |
| independent reviewer | review tokens + time + residual miss loss is the cheapest option |
| Sovereign | high/critical risk (rule), a random audit draw, or the cheapest option |

- **Cost:** token-equivalents: review tokens (dearer as the spend limit nears), wall time, human attention and latency, plus `P(wrong) × loss(risk)`.
- **Score:** verified merit only. An auto-accept casts no merit vote, so auto-accepting more cannot raise the score that justified it.
- **Random audit:** at least 5% of would-be auto-accepts (a `gates.py` rule) go to the Sovereign, drawn independently of the score. Only these verdicts calibrate τ.
- **Guarantee:** Learn-then-Test fixed-sequence testing with a Clopper-Pearson bound. With probability ≥ 1−δ, the false-accept rate among auto-accepted results is ≤ ε. With no audits there is no τ, and nothing is auto-accepted.
- **Reported curve** (`acceptrouter.report`): ε versus the share of human reviews avoided. This is the headline number for "the human-AI loop can be delegated to routers".
- **Mode:** shadow by default. Enforcement is `plane.set_mode(conn, "acceptance_router", "enforce", reason)`.

Honest status: evidence routing has not yet beaten the best static agent on the synthetic suites (`docs/EVALUATION.md`). The thesis stands or falls on real-repository suites where acceptance actually separates agents.
