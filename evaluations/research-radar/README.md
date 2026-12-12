# Research Radar

Fixed rolling discovery mechanism, delivered as an importable automation
definition (`definition.json`) executed by the existing automation runtime
(schedule trigger -> `agent.run` step -> resident Turn worker with tools).

## Install

```sh
# requestId/expectedRevision follow the definitions API envelope;
# the wrapped definition below is the file content verbatim.
PUT /api/v4/automations/definitions/research-radar
{
  "requestId": "<unique>",
  "expectedRevision": 0,
  "definition": { ...contents of definition.json... }
}
```

## What runs each cycle

1. Monday 09:00 (Asia/Shanghai, `catchUp: latest`, overlap `serialize`)
   the automation clock starts one run; the agent executes the frozen
   objective.
2. Per direction: `produce_research` with `discovery_target=60` and no
   seeds -> resident search job (keyword rounds + citation graph) parses
   the corpus into the library -> harvest -> survey -> ideate -> evaluate
   -> publish. Interrupted runs are resumed, never duplicated.
3. Cross-run portfolio fingerprinting in the ideate stage rejects
   mechanisms already accepted in earlier cycles before judging spends
   model budget on them.
4. The run report lists accepted ideas per direction with linked gaps and
   novelty scores, and states incomplete coverage explicitly. Internal
   scores are never acceptance evidence.

## Retargeting

Edit the direction list inside the objective (definition revision bump via
the definitions API). Keep `discovery_target`, budgets and overlap frozen:
changing the scan width between cycles makes week-over-week reports
incomparable. For quality measurement, pair this with the frozen plan in
`evaluations/research-e2e/tasks.json` and
`tofu-research-quality-compare --require-efficiency`.
