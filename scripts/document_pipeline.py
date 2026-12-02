#!/usr/bin/env python3
"""Run the staged document writing pipeline on a paper (or resume) directory.

Usage:
  scripts/document_pipeline.py run <doc_dir> [--draft MAIN.tex] [--writer-model M]
                                   [--workdir DIR] [--owner-user-id N] [--endpoint URL]
                                   [--portfolio-policy NAME]
  scripts/document_pipeline.py status <workdir>
  scripts/document_pipeline.py rules <paper|resume|longform>
  scripts/document_pipeline.py venues
  scripts/document_pipeline.py check-venue <edition|venue> [--workdir DIR]
  scripts/document_pipeline.py provenance <workdir>
  scripts/document_pipeline.py tex-check <main.tex> --log <build/main.log>
  scripts/document_pipeline.py conformance <paper_dir> --venue V [--year Y]
                                   [--track T] [--paper-type P]
                                   [--stage submission|rebuttal|camera_ready]
                                   [--main main.tex] [--identities "Name One,Name Two"]
                                   [--portfolio-policy NAME] [--json]
  scripts/document_pipeline.py venue-freshness [edition …]
  scripts/document_pipeline.py venue-pin <archive URL> --sample <sample.tex>
                                   [--kit-dir D] [--suffix .sty] [--workdir DIR]
  scripts/document_pipeline.py simulate-review <paper_dir_or_pdf> [--venue V]
                                   [--models M1,M2] [--output DIR] [--endpoint URL] [--json]
  scripts/document_pipeline.py from-research <research.json> --out <paper_dir>
                                   [--venue acl] [--paper-type long] [--idea-index 0]
                                   [--writer-model M] [--judge-model J]
  scripts/document_pipeline.py generate-figures <paper_dir> [--summary PATH]
                                   [--csv PATH ...] [--out DIR]
  scripts/document_pipeline.py slides <paper_dir> [--lang en|zh] [--max-pages 10]
                                   [--style academic] [--model M] [--workdir DIR]
                                   [--endpoint URL]

<doc_dir> holds ``document_brief.json`` (and ``dossier.json``; optional when
revising an existing draft). ``--draft main.tex`` revises the LaTeX draft
already in <doc_dir> by targeted edits instead of writing from the dossier;
it is recorded in the brief (``draft.main``). ``--writer-model`` names the
writer for this run (``writer_model``). The default workdir is
``<doc_dir>/.pipeline``. A CLI process cannot open the running server's model
slots, so model calls go to the running Tofu server's OpenAI-compatible
endpoint (default http://127.0.0.1:15000/v1/chat/completions), which applies
its model routing, keys and accounting.

Exit status: 0 delivered; 2 a stage gate refused or a measured
``timeout``/``harness_error`` (stage, errors and artifact folder printed; fix
the input and rerun, unchanged stages resume); 1 the run could not proceed
(bad arguments, missing brief/dossier/draft or a file the brief names,
unwritable workdir or ``output_dir``, missing toolchain, unreachable network
route or model endpoint). ``run`` uses the shared
``lib/production/deliverable_launch.py`` preflight and writes
``<workdir>/launch_result.json``. ``check-venue`` fetches the pinned official kit and
compiles its official sample paper: 0 clean, 2 the sample did not compile.
``conformance`` exits 0 only when every row passes and the paper is
submission-ready, 2 otherwise. ``venue-freshness`` exits 0 only when every
checked edition is ``current``. ``provenance`` and ``tex-check`` exit 2 when
their gate finds an unsourced item or an error/warning row.

Every command is a thin wrapper over ``lib/longform/documents/``; ``run``
also uses the shared ``lib/production/deliverable_launch.py`` preflight and
outcome taxonomy, and ``tex-check`` uses ``lib/paper/checks.py``. The pipeline
itself lives in the library, never here.
"""
from __future__ import annotations

import argparse
import json
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))


class _Parser(argparse.ArgumentParser):
    """Usage errors are setup errors, not stage refusals (exit 1)."""

    def error(self, message):
        self.print_usage(sys.stderr)
        self.exit(1, f'{self.prog}: error: {message}\n')


def _install_model_route(model: dict) -> None:
    from evaluations.slides_bench import llm_bridge
    llm_bridge.install_model_route(model)


def _status(workdir: Path) -> int:
    from lib.longform.documents.pipeline import STAGE_NAMES
    if not workdir.is_dir():
        print(f'no workdir at {workdir}', file=sys.stderr)
        return 1
    folder = workdir / 'artifacts'
    for index, name in enumerate(STAGE_NAMES, 1):
        path = folder / f'{index:02d}-{name}.json'
        print(f'{index:02d} {name:9s} {"artifact " + str(path) if path.is_file() else "-"}')
    models = folder / 'models.json'
    if models.is_file():
        print('\nmodel per call:')
        for row in json.loads(models.read_text(encoding='utf-8')):
            print(f'  {row["stage_call"]:24s} {row["role"]:6s} requested={row["requested"]} '
                  f'reported={row["reported"]}')
    return 0


def _rules(doc_type: str) -> int:
    from lib.longform.documents.rules import rules_for
    for rule in rules_for(doc_type):
        where = f' [stage {rule.stage}]' if rule.stage else ''
        print(f'{rule.id} ({rule.kind}{where}): {rule.text}\n    origin: {rule.origin}')
    return 0


def _venues() -> int:
    from lib.longform.documents import venue_registry as reg
    rows = reg.editions()
    if not rows:
        print('no venue editions in the registry', file=sys.stderr)
        return 1
    for ed in rows:
        limits = '; '.join(
            f'{paper_type}: ' + ', '.join(f'{stage} {pages}'
                                          for stage, pages in stages.items())
            for paper_type, stages in (ed.get('page_limits') or {}).items()) or '-'
        anonymity = (ed.get('anonymity') or {}).get('rule') or '-'
        source = (((ed.get('archive_source') or {}).get('source') or {}).get('url')
                  or (ed.get('archive') or {}).get('url') or '-')
        limit_source = ((ed.get('page_limits_rule') or {}).get('source') or {}).get(
            'url') or '-'
        print(f'{ed["id"]}  {ed.get("conference") or ""}  [{ed["status"]}]')
        print(f'    body pages: {limits}')
        print(f'    anonymity:  {anonymity}')
        print(f'    archive:    {source}')
        print(f'    limits:     {limit_source}')
    return 0


def _resolve_edition(name: str) -> str:
    """An edition id, or the single pinned edition of a venue name."""
    from lib.longform.documents import venue_registry as reg
    catalogue = reg.load_catalogue()
    ids = {row['id'] for row in reg.editions(catalogue=catalogue)}
    if name in ids:
        return name
    pinned = [row['id'] for row in reg.editions(name, catalogue=catalogue)
              if row['status'] == 'pinned']
    if len(pinned) == 1:
        return pinned[0]
    if not pinned:
        raise reg.TemplateRefused(
            f'{name!r} is neither an edition id nor a venue with a pinned edition; '
            f'editions: {", ".join(sorted(ids))}')
    raise reg.TemplateRefused(
        f'{name!r} names several pinned editions ({", ".join(pinned)}); '
        'pass an edition id')


def check_venue(edition: str, workdir: Path) -> dict:
    """Fetch the pinned official kit and compile its official sample."""
    from lib.longform.documents import venue_registry as reg
    from lib.longform.documents.venues import fetch_official_kit
    from lib.paper.latex_layout import compile_project
    edition_id = _resolve_edition(edition)
    kit = fetch_official_kit(edition_id, workdir / edition_id)
    result = compile_project(Path(kit['sample_dir']),
                             engine=kit.get('engine') or 'pdflatex',
                             main=kit['sample'])
    log = Path(kit['sample_dir']) / (Path(kit['sample']).stem + '.log')
    text = log.read_text(encoding='utf-8', errors='replace') if log.is_file() else ''
    ed = reg.edition(edition_id)
    return {'venue': kit['venue'], 'edition': edition_id, 'year': kit['year'],
            'landing_page': kit['landing_page'], 'source_url': kit['source_url'],
            'upstream_commit': kit['upstream_commit'],
            'archive_sha256': kit['archive_sha256'], 'kit_files': sorted(kit['files']),
            'sample': kit['sample'], 'compile_status': result.get('status'),
            'errors': result.get('errors') or [], 'pdf': result.get('pdf') or '',
            'overfull_boxes': text.count('\nOverfull '),
            'page_limits': ed.get('page_limits') or {},
            'anonymity': kit['anonymity']}


def _provenance(workdir: Path) -> int:
    from lib.longform.documents.pipeline import audit_provenance
    report = audit_provenance(str(workdir), str(workdir.resolve().parent))
    print(json.dumps(report, ensure_ascii=False, indent=2))
    if report['unsourced']:
        print(f'{len(report["unsourced"])} unsourced item(s)', file=sys.stderr)
        return 2
    return 0


def _tex_check(main: str, log: str) -> int:
    from lib.paper.checks import run_tex_checks
    main_path = Path(main).resolve()
    rows = run_tex_checks(main_path.parent, main_path.name, log=Path(log))
    for row in rows:
        where = row.get('file') or ''
        if where and row.get('line'):
            where = f'{where}:{row["line"]}'
        print(f'{row["severity"].upper():7s} {row["code"]}: {row["message"]}'
              + (f' [{where}]' if where else ''))
    failures = [row for row in rows if row['severity'] in ('error', 'warning')]
    print(f'{len(rows)} row(s); {len(failures)} error/warning row(s)')
    return 2 if failures else 0


def _conformance(args) -> int:
    from lib.longform.documents import conformance as cf
    from lib.longform.documents import venue_registry as reg
    resolved = reg.resolve(args.venue, args.year, track=args.track or None,
                           paper_type=args.paper_type or None, stage=args.stage)
    identities = [name.strip() for name in (args.identities or '').split(',')
                  if name.strip()]
    report = cf.check_paper(
        Path(args.paper_dir).resolve(), args.main, resolved['edition'],
        stage=resolved['stage'], track=resolved['track'] or '',
        paper_type=resolved['paper_type'], identities=identities,
        page_limit=resolved['page_limit'],
        submission_ready=resolved['submission_ready'],
        draft_label=resolved['draft_label'],
        portfolio_policy=args.portfolio_policy)
    for row in report['rows']:
        print(f'{"PASS" if row["ok"] else "FAIL"} {row["check"]}: {row["detail"]}')
    verdict = 'conforms' if report['passed'] else 'non-conforming'
    if not report['submission_ready']:
        verdict += '; not submission-ready'
        if report.get('draft_label'):
            verdict += f' ({report["draft_label"]})'
    print(verdict)
    if args.json:
        print(json.dumps(report, ensure_ascii=False, indent=2))
    return 0 if report['passed'] and report['submission_ready'] else 2


def _venue_freshness(edition_ids: list[str]) -> int:
    from lib.longform.documents import venue_registry as reg
    targets = ([reg.edition(_resolve_edition(item)) for item in edition_ids]
               if edition_ids else reg.editions())
    if not targets:
        print('no venue editions in the registry', file=sys.stderr)
        return 1
    verdicts = []
    for ed in targets:
        report = reg.check_freshness(ed)
        verdicts.append(report['verdict'])
        print(json.dumps(report, ensure_ascii=False))
        print(f'{ed["id"]}: {report["verdict"]}', file=sys.stderr)
    return 0 if all(verdict == 'current' for verdict in verdicts) else 2


def _venue_pin(args) -> int:
    from lib.longform.documents.venue_registry import pin_archive
    workdir = Path(args.workdir or tempfile.mkdtemp(prefix='venue-pin-'))
    report = pin_archive(args.url, kit_dir=args.kit_dir,
                         suffixes=tuple(args.suffix or ('.sty', '.cls', '.bst')),
                         sample=args.sample, workdir=workdir)
    print(json.dumps({'workdir': str(workdir), **report},
                     ensure_ascii=False, indent=2))
    return 0


def _run(args) -> int:
    from evaluations.slides_bench.llm_bridge import ModelEndpointUnavailable
    from lib.http_transport.connection_setup import NetworkRoutesExhausted
    from lib.production.deliverable_launch import exit_status, launch, load_contract

    doc_dir = Path(args.doc_dir).resolve()
    workdir = Path(args.workdir).resolve() if args.workdir else doc_dir / '.pipeline'
    parameters = {}
    if args.draft:
        parameters['draft'] = args.draft
    if args.portfolio_policy:
        parameters['portfolio_policy'] = args.portfolio_policy
    model = {'endpoint': args.endpoint}
    if args.writer_model:
        model['name'] = args.writer_model
    contract = load_contract({
        'schema_version': 1,
        'kind': 'document',
        'inputs': {'doc_dir': str(doc_dir)},
        'parameters': parameters,
        'output_dir': str(workdir),
        'model': model,
        'budget': {'deadline_s': None},
        'owner_user_id': args.owner_user_id,
        'required_tools': [],
    }, base_dir=doc_dir)

    def emit(event):
        keys = ('type', 'stage', 'index', 'total', 'attempt', 'elapsed_s', 'errors', 'detail')
        print(json.dumps({key: event.get(key) for key in keys
                          if event.get(key) is not None}, ensure_ascii=False), flush=True)

    record = launch(contract, install_model_route=_install_model_route,
                    infra_exceptions=(NetworkRoutesExhausted, ModelEndpointUnavailable),
                    emit=emit)
    result_file = Path(contract['output_dir']) / 'launch_result.json'
    if record['outcome'] == 'scored' and record.get('delivered'):
        print(json.dumps(record['summary'], ensure_ascii=False, indent=2))
        return 0
    if record['outcome'] == 'scored':
        print(f"REFUSED at stage {record.get('stage')!r}: {record.get('detail')}",
              file=sys.stderr)
        for item in record.get('errors') or []:
            print(f'  - {item}', file=sys.stderr)
        print(f'artifacts: {workdir / "artifacts"}', file=sys.stderr)
        print(f'outcome: {result_file}', file=sys.stderr)
        return exit_status(record)
    print(f"FAILED ({record['outcome']}): {record.get('detail') or ''}".rstrip(),
          file=sys.stderr)
    for row in record.get('preflight') or []:
        if not row.get('ok'):
            print(f"  - {row.get('check')}: {row.get('detail')}", file=sys.stderr)
    print(f'outcome: {result_file}', file=sys.stderr)
    return exit_status(record)


def _simulate_review(args) -> int:
    from lib.longform.documents.render import pdf_text
    from lib.longform.documents.review import committee_review, format_committee_review_md
    from lib.longform.documents.types import document_type

    target = Path(args.target).resolve()
    title = ''
    venue = args.venue or ''
    pdf_path: Path | None = None
    text = ''
    out_dir: Path

    if target.is_file() and target.suffix.lower() == '.pdf':
        pdf_path = target
        text = pdf_text(pdf_path)
        title = target.stem
        out_dir = Path(args.output).resolve() if args.output else target.parent
    elif target.is_dir():
        delivered = target / 'delivered' if (target / 'delivered').is_dir() else target
        manifest_path = delivered / 'manifest.json'
        brief_path = target / 'document_brief.json'
        if manifest_path.is_file():
            manifest = json.loads(manifest_path.read_text(encoding='utf-8'))
            title = str(manifest.get('title') or '')
            if not venue:
                venue = str((manifest.get('template') or {}).get('conference')
                            or (manifest.get('template') or {}).get('edition') or '')
            cand_pdf = delivered / str(manifest.get('pdf') or '')
            if cand_pdf.is_file():
                pdf_path = cand_pdf
        if brief_path.is_file():
            brief = json.loads(brief_path.read_text(encoding='utf-8'))
            title = title or str(brief.get('title') or '')
            venue = venue or str(brief.get('venue') or '')
        if pdf_path is None:
            for probe in (delivered.glob('*.pdf'),
                          (target / '.pipeline' / 'build').glob('*.pdf')):
                pdfs = sorted(probe)
                if pdfs:
                    pdf_path = pdfs[0]
                    break
        if pdf_path is not None:
            text = pdf_text(pdf_path)
        else:
            revise_art = target / '.pipeline' / 'artifacts' / '08-revise.json'
            if revise_art.is_file():
                secs = json.loads(revise_art.read_text(encoding='utf-8')).get('sections') or {}
                text = '\n\n'.join(f'### {k}\n{v}' for k, v in secs.items())
        out_dir = Path(args.output).resolve() if args.output else delivered
    else:
        print(f'target not found: {target}', file=sys.stderr)
        return 1

    if not text.strip():
        print(f'no readable paper text or PDF found under {target}', file=sys.stderr)
        return 1

    models = [m.strip() for m in str(args.models).split(',') if m.strip()]
    if not models:
        print('at least one judge model is required (--models)', file=sys.stderr)
        return 1
    _install_model_route({'endpoint': args.endpoint, 'name': models[0]})
    report = committee_review(
        title=title or target.name,
        venue=venue or 'ACL',
        text=text,
        rubric=document_type('paper').rubric,
        models=models,
        pdf_path=pdf_path,
    )
    out_dir.mkdir(parents=True, exist_ok=True)
    (out_dir / 'simulated_pc_review.json').write_text(
        json.dumps(report, ensure_ascii=False, indent=2), encoding='utf-8')
    md = format_committee_review_md(report)
    (out_dir / 'simulated_pc_review.md').write_text(md, encoding='utf-8')
    if args.json:
        print(json.dumps(report, ensure_ascii=False, indent=2))
    else:
        print(md)
    return 0 if report.get('decision') in ('accept', 'borderline_accept') else 2


def _from_research(args) -> int:
    from lib.longform.documents.experiments import direction_from_research
    payload = json.loads(Path(args.research_json).read_text(encoding='utf-8'))
    out = direction_from_research(
        payload,
        args.out,
        venue=args.venue,
        venue_year=args.venue_year,
        paper_type=args.paper_type,
        idea_index=args.idea_index,
        writer_model=args.writer_model or '',
        judge_model=args.judge_model,
        project_lead=args.project_lead,
    )
    print(json.dumps(out, ensure_ascii=False, indent=2))
    return 0


def _generate_figures(args) -> int:
    from lib.longform.documents.render import generate_vector_figures
    report = generate_vector_figures(
        args.paper_dir,
        summary_path=args.summary or None,
        csv_paths=args.csv or None,
        out_dir=args.out or None,
    )
    print(json.dumps(report, ensure_ascii=False, indent=2))
    warnings = [w for fig in report['figures'] for w in fig.get('warnings') or []]
    return 2 if warnings else 0


def _slides(args) -> int:
    from lib.longform.documents.render import export_paper_slides
    _install_model_route({'endpoint': args.endpoint, 'name': args.model or 'gpt-5.5'})
    summary = export_paper_slides(
        args.paper_dir,
        workdir=args.workdir or None,
        lang=args.lang,
        max_pages=args.max_pages,
        style=args.style,
        model=args.model or None,
    )
    print(json.dumps(summary, ensure_ascii=False, indent=2))
    return 0 if Path(summary['pptx']).is_file() else 2


def build_parser() -> argparse.ArgumentParser:
    parser = _Parser(description=__doc__,
                     formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest='command', required=True)
    run = sub.add_parser('run')
    run.add_argument('doc_dir')
    run.add_argument('--draft', help='existing LaTeX main file in doc_dir to revise')
    run.add_argument('--writer-model', help='writer model for this run')
    run.add_argument('--workdir')
    run.add_argument('--owner-user-id', type=int)
    run.add_argument('--endpoint', default='http://127.0.0.1:15000/v1/chat/completions')
    run.add_argument('--portfolio-policy')
    status = sub.add_parser('status')
    status.add_argument('workdir')
    rules = sub.add_parser('rules')
    rules.add_argument('doc_type', choices=('paper', 'resume', 'longform'))
    sub.add_parser('venues')
    venue = sub.add_parser('check-venue')
    venue.add_argument('edition')
    venue.add_argument('--workdir')
    provenance = sub.add_parser('provenance')
    provenance.add_argument('workdir')
    tex = sub.add_parser('tex-check')
    tex.add_argument('main')
    tex.add_argument('--log', required=True)
    conformance = sub.add_parser('conformance')
    conformance.add_argument('paper_dir')
    conformance.add_argument('--venue', required=True)
    conformance.add_argument('--year', type=int)
    conformance.add_argument('--track')
    conformance.add_argument('--paper-type')
    conformance.add_argument('--stage', choices=('submission', 'rebuttal', 'camera_ready'),
                             default='submission')
    conformance.add_argument('--main', default='main.tex')
    conformance.add_argument('--identities', default='')
    conformance.add_argument('--portfolio-policy')
    conformance.add_argument('--json', action='store_true')
    freshness = sub.add_parser('venue-freshness')
    freshness.add_argument('editions', nargs='*')
    pin = sub.add_parser('venue-pin')
    pin.add_argument('url')
    pin.add_argument('--sample', required=True)
    pin.add_argument('--kit-dir', default='')
    pin.add_argument('--suffix', action='append')
    pin.add_argument('--workdir')
    sim = sub.add_parser('simulate-review')
    sim.add_argument('target', help='paper directory, delivered directory, or compiled PDF')
    sim.add_argument('--venue', default='', help='target CCF-A conference (e.g. ACL 2026, NeurIPS 2026)')
    sim.add_argument('--models', default='gpt-5.5,gpt-6.1-sol',
                     help='comma-separated frontier judge models for the 3-reviewer PC + AC')
    sim.add_argument('--output', default='', help='output directory for simulated_pc_review.{json,md}')
    sim.add_argument('--endpoint', default='http://127.0.0.1:15000/v1/chat/completions')
    sim.add_argument('--json', action='store_true')
    fr = sub.add_parser('from-research')
    fr.add_argument('research_json', help='JSON output from produce_research (survey + accepted ideas)')
    fr.add_argument('--out', required=True, help='target paper directory to initialize')
    fr.add_argument('--venue', default='arr')
    fr.add_argument('--venue-year', type=int, default=None)
    fr.add_argument('--paper-type', default='long')
    fr.add_argument('--idea-index', type=int, default=0)
    fr.add_argument('--writer-model', default='')
    fr.add_argument('--judge-model', default='gpt-5.5')
    fr.add_argument('--project-lead', default='research-lead')
    gf = sub.add_parser('generate-figures')
    gf.add_argument('paper_dir', help='paper directory containing results/summary.json and/or CSVs')
    gf.add_argument('--summary', default='', help='explicit path to summary.json')
    gf.add_argument('--csv', action='append', default=[], help='explicit CSV path(s) to plot')
    gf.add_argument('--out', default='', help='output figure directory (default <paper_dir>/figures)')
    sl = sub.add_parser('slides')
    sl.add_argument('paper_dir', help='delivered paper directory')
    sl.add_argument('--lang', default='en', choices=('en', 'zh'))
    sl.add_argument('--max-pages', type=int, default=10)
    sl.add_argument('--style', default='academic')
    sl.add_argument('--model', default='')
    sl.add_argument('--workdir', default='')
    sl.add_argument('--endpoint', default='http://127.0.0.1:15000/v1/chat/completions')
    return parser


def main(argv=None) -> int:
    args = build_parser().parse_args(argv)
    try:
        if args.command == 'status':
            return _status(Path(args.workdir))
        if args.command == 'rules':
            return _rules(args.doc_type)
        if args.command == 'venues':
            return _venues()
        if args.command == 'check-venue':
            workdir = Path(args.workdir or tempfile.mkdtemp(prefix='venue-check-'))
            report = check_venue(args.edition, workdir)
            print(json.dumps(report, indent=2))
            for error in report['errors']:
                print(error, file=sys.stderr)
            clean = report['compile_status'] == 'success' and not report['errors']
            return 0 if clean else 2
        if args.command == 'provenance':
            return _provenance(Path(args.workdir))
        if args.command == 'tex-check':
            return _tex_check(args.main, args.log)
        if args.command == 'conformance':
            return _conformance(args)
        if args.command == 'venue-freshness':
            return _venue_freshness(args.editions)
        if args.command == 'venue-pin':
            return _venue_pin(args)
        if args.command == 'simulate-review':
            return _simulate_review(args)
        if args.command == 'from-research':
            return _from_research(args)
        if args.command == 'generate-figures':
            return _generate_figures(args)
        if args.command == 'slides':
            return _slides(args)
        return _run(args)
    except BrokenPipeError:
        # A consumer such as `head` closed the pipe; not a failure of the check.
        return 0
    except Exception as exc:
        from lib.longform.documents.venue_registry import TemplateRefused
        if isinstance(exc, TemplateRefused):
            print(f'REFUSED: {exc}', file=sys.stderr)
            return 2
        print(f'FAILED: {type(exc).__name__}: {exc}', file=sys.stderr)
        return 1


if __name__ == '__main__':
    sys.exit(main())
