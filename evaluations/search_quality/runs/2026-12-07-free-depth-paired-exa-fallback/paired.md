# Free depth comparison: free-depth-cases-v1

Cases: 6. Frozen: 2026-12-06.

| Arm | Case | Facts | Authority host | ms | Error |
|---|---|---:|---|---:|---|
| tofu-free | wcag-target | 2/2 | 1/1 | 10806 | no |
| tofu-free | postgres-isolation | 2/2 | 1/1 | 9932 | no |
| tofu-free | boe-ley-39-2015 | 2/2 | 1/1 | 8864 | no |
| tofu-free | hko-typhoon | 2/2 | 1/1 | 9200 | no |
| tofu-free | eu-data-act | 2/2 | 1/1 | 9809 | no |
| tofu-free | databricks-university | 2/2 | 1/1 | 9878 | no |
| pi | wcag-target | 2/2 | 1/1 | 2427 | no |
| pi | postgres-isolation | 2/2 | 1/1 | 2932 | no |
| pi | boe-ley-39-2015 | 2/2 | 1/1 | 2059 | no |
| pi | hko-typhoon | 2/2 | 1/1 | 2412 | no |
| pi | eu-data-act | 2/2 | 1/1 | 3538 | no |
| pi | databricks-university | 2/2 | 1/1 | 2918 | no |

## Totals

- **tofu-free**: facts 12/12; errors 0; mean 9748 ms; declared cost $0.
- **pi**: facts 12/12; errors 0; mean 2714 ms; declared cost $0.

## Limits

- Literal facts are not semantic entailment or answer correctness.
- Authority-host presence is a discovery hint, never document credit.
- Each arm must use the same cases, model/tool surface and declared budget.
- Missing or failed cases stay in the denominator.
