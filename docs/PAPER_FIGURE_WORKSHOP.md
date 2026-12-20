# Figure workshop house style

Authority for the per-figure-type house style used by generated paper figures
and the figure depth audit gate. Source of truth:
`packages/tofu-research/src/research/figures.rs` (section 9) and
`packages/tofu-research/src/research/figure_depth_audit.rs`.

## Spec

`figures::house_style_spec(role)` returns an executable `HouseStyleSpec` per
`FigureRole` (`ConceptHero`, `MethodDiagram`, `ResultChart`, `Other`), mapping
the renderable kinds via `figure_role_for_kind`. Each spec states:

- margins/whitespace (standalone border, inner padding, panel gutter),
- text amount and font size (`font_command`, `max_label_chars`, `max_prose_chars`,
  `min_font_pt` floor at 7pt; `\tiny` forbidden),
- palette/style (`PalettePreset` default Editorial plus allowed colorblind-tested
  presets),
- layout (default canvas width, `min_panel_width_fraction`,
  `max_panels_per_row`, vertical centering),
- standalone comprehension without caption,
- forbidden patterns and the machine-readable `FigureStyleConstraints`.

`house_style_workshop_json()` emits all roles under schema
`tofu.paper.figure_house_style/v1` for tooling and audit consumers.

## Component layout and asset generation

- `plan_figure_components(role, &[FigureComponent], total_width_cm)` returns a
  deterministic centered row layout; it refuses large prose blocks, narrow
  panels, unknown kinds, overfull rows, and never emits top-aligned placements.
- `generate_figure_assets(kind, spec, palette, width_cm)` renders a typed spec
  JSON into the TikZ body, a `standalone` document (`wrap_standalone_tex_at_width`),
  and the preamble under the house palette.

## Audit gate

`figure_depth_audit::audit_figure_depth_with_style(input, constraints)` and
`audit_figure_style(input)` enforce the constraints on supplied presentation
facts (`prose_chars`, `caption_dependent`, `panel_width_fraction`,
`panel_gutter_cm`, `panel_vertical_alignment`, `font_size_pt`, `palette`).
Findings: `large_prose_block`, `caption_dependent_meaning`, `narrow_panel`,
`top_aligned_panel`, `cramped_panel`, `font_below_house_style`,
`palette_not_house_style`, plus label budget warnings. Omitted (`None`) fields
are never guessed. Existing depth rules (`audit_figure_depth`) are unchanged.

`audit_figures_with_style` aggregates every figure for paper readiness and
render gates: every finding and every omitted presentation fact is a blocking
error; omitted facts make the summary `unverified` and a paper with bad or
unverified figures can never be green. Cross-figure palette inconsistency is
reported as `palette_not_house_style`.

## Verification

```sh
cargo test --locked --offline -p tofu-research --lib research::figure_depth_audit
cargo test --locked --offline -p tofu-research --lib research::figures::workshop_tests
```
