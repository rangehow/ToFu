#!/usr/bin/env python3
"""Golden-document corpus runner for the document workers (pptx, docx, pdf)."""
from __future__ import annotations

import argparse
import base64
import hashlib
import io
import json
import os
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
import zipfile
from typing import Any

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
CORPUS = os.path.join(REPO, 'tests', 'fixtures', 'golden_documents')
MANIFEST = os.path.join(CORPUS, 'manifest.json')
TOLERANCES = os.path.join(CORPUS, 'tolerances.json')
MANIFEST_SCHEMA = 'tofu.golden-documents/v1'
BLOB = '$blob'


def _rust(op: str, payload: dict[str, Any]) -> Any:
    if REPO not in sys.path:
        sys.path.insert(0, REPO)
    from tofu_db import _ops_rust_bridge
    return _ops_rust_bridge.call(f'scripts.golden_documents.{op}', payload)


def default_private_root() -> str:
    try:
        common = subprocess.run(
            ['git', 'rev-parse', '--path-format=absolute', '--git-common-dir'],
            cwd=REPO, capture_output=True, text=True, check=True).stdout.strip()
        main_dir = os.path.dirname(common)
    except (OSError, subprocess.CalledProcessError):
        main_dir = REPO
    return os.path.join(main_dir, 'data', 'golden_documents')


def sha256_file(path: str) -> str: return _rust('sha256_file', {'path': path})
def tree_files(root: str) -> list[str]: return _rust('tree_files', {'root': root})
def tree_digest(path: str) -> tuple[str, int]:
    digest, size = _rust('tree_digest', {'path': path})
    return digest, int(size)
def canonical_json(value) -> str: return _rust('canonical_json', {'value': value})
def load_json(path: str):
    with open(path, encoding='utf-8') as handle:
        return json.load(handle)
def write_json(path: str, value) -> None: _rust('write_json', {'path': path, 'value': value})
def load_tolerances() -> dict: return load_json(TOLERANCES)


# ── Python worker operations ────────────────────────────────────────────

def _blob(rel: str, kind: str) -> dict: return {BLOB: rel, 'kind': kind}

def _write_blob(out: str, rel: str, data: bytes, kind: str) -> dict:
    path = os.path.join(out, rel)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, 'wb') as handle:
        handle.write(data)
    return _blob(rel, kind)

def _deck(input_path):
    from lib.slides.pptd import parse_deck
    return parse_deck(os.path.join(input_path, 'deck.pptd'))

def _store_registered_fonts(deck) -> None:
    import lib.design_sys.fonts as fonts
    from lib.slides.render_html import collect_families
    for family in sorted(collect_families(deck)):
        face = fonts.resolve_font(family)
        for source in face.sources if face is not None else ():
            fonts.ensure_font(face.id, source.weight, download=True)

def py_doc_extract(input_path, out, params):
    from lib.doc_parser import extract_document_text
    with open(input_path, 'rb') as h:
        return extract_document_text(h.read(), os.path.basename(input_path),
                                     max_chars=int(params.get('max_chars', 0)),
                                     robust=bool(params.get('robust', False)))

def py_pdf_parse(input_path, out, params):
    from lib.pdf_parser.core import parse_pdf
    with open(input_path, 'rb') as h:
        res = parse_pdf(h.read(), text_mode=params.get('text_mode', 'rich'),
                        max_text_chars=int(params.get('max_text_chars', 0)),
                        max_pages=int(params.get('max_pages', 0)),
                        max_images=params.get('max_images'),
                        max_image_width=int(params.get('max_image_width', 1024)))
    for i, img in enumerate(res['images']):
        ext = {'image/jpeg': 'jpg', 'image/png': 'png'}.get(img.get('mediaType'), 'bin')
        img['base64'] = _write_blob(out, f'images/{i:03d}.{ext}', base64.b64decode(img['base64']), 'raster')
    return res

def py_slides_import(input_path, out, params):
    import yaml
    from lib.slides.import_pptx import import_pptx
    deck_dir = os.path.join(out, 'deck')
    report = import_pptx(input_path, deck_dir, title=params.get('title', ''),
                         slide_numbers=params.get('slide_numbers'))
    deck = {}
    for rel in tree_files(deck_dir):
        full = os.path.join(deck_dir, rel)
        if rel.endswith(('.pptd', '.page')):
            with open(full, encoding='utf-8') as h:
                deck[rel] = yaml.safe_load(h)
        else:
            deck[rel] = _blob(os.path.relpath(full, out).replace(os.sep, '/'), 'bytes')
    return {'report': {'pages': report['pages'], 'theme': report['theme'], 'skipped': report['skipped']}, 'deck': deck}

def py_slides_import_html(input_path, out, params):
    from lib.slides.import_pptx import import_pptx
    from lib.slides.pptd import parse_deck
    from lib.slides.render_html import render_page_html
    report = import_pptx(input_path, os.path.join(out, 'deck'), slide_numbers=params.get('slide_numbers'))
    deck = parse_deck(report['manifest'])
    _store_registered_fonts(deck)
    return {'pages': [render_page_html(deck, p, page_index=i, fetch_fonts=False) for i, p in enumerate(deck.pages)]}

def py_slides_pptx_preview(input_path, out, params):
    from lib.slides.import_pptx import import_pptx
    from lib.slides.pptd import parse_deck
    from lib.slides.pptx_preview import pptx_geometry, render_pptx_page
    with tempfile.TemporaryDirectory(prefix='golden-fonts-') as scratch:
        _store_registered_fonts(parse_deck(import_pptx(input_path, os.path.join(scratch, 'deck'))['manifest']))
    geometry, pages = pptx_geometry(input_path), []
    for index in params.get('pages') or range(geometry['pageCount']):
        rel = f'pages/{index:02d}.png'
        os.makedirs(os.path.join(out, 'pages'), exist_ok=True)
        info = render_pptx_page(input_path, index, os.path.join(out, rel), scale=float(params.get('scale', 1.0)))
        pages.append({'index': index, **info, 'png': _blob(rel, 'raster')})
    return {'geometry': geometry, 'pages': pages}

def py_slides_inspect(input_path, out, params):
    from lib.slides.pptx_qa import inspect_pptx_package
    return inspect_pptx_package(input_path)

def py_slides_export(input_path, out, params):
    from lib.slides.export_pptx import export_pptx
    summary = export_pptx(_deck(input_path), os.path.join(out, 'deck.pptx'),
                          embed_fonts=bool(params.get('embed_fonts', True)))
    summary.pop('output', None)
    summary['packageValidation'].pop('output', None)
    return {'summary': summary, 'package': _blob('deck.pptx', 'ooxml')}

def py_slides_render_html(input_path, out, params):
    from lib.slides.render_html import render_page_html
    deck = _deck(input_path)
    return {'pages': [render_page_html(deck, p, page_index=i, fetch_fonts=bool(params.get('fetch_fonts', True)))
                      for i, p in enumerate(deck.pages)]}

def py_slides_render_png(input_path, out, params):
    from lib.slides.render_png import render_previews
    manifest = render_previews(_deck(input_path), out, scale=float(params.get('scale', 1.0)))
    pages = [{'index': p['index'], 'png': _blob(os.path.relpath(p['png'], out).replace(os.sep, '/'), 'raster')}
             for p in manifest['pages']]
    return {'ok': manifest['ok'], 'failed': manifest['failed'], 'pages': pages}

PYTHON_OPERATIONS = {
    'doc.extract': py_doc_extract, 'pdf.parse': py_pdf_parse, 'slides.import_pptx': py_slides_import,
    'slides.import_html': py_slides_import_html, 'slides.pptx_preview': py_slides_pptx_preview,
    'slides.inspect_pptx': py_slides_inspect, 'slides.export_pptx': py_slides_export,
    'slides.render_html': py_slides_render_html, 'slides.render_png': py_slides_render_png,
}

def run_python_operation(op: str, input_path: str, out: str, params: dict) -> None:
    if REPO not in sys.path:
        sys.path.insert(0, REPO)
    result = PYTHON_OPERATIONS[op](input_path, out, params)
    write_json(os.path.join(out, 'result.json'), json.loads(json.dumps(result, default=list)))


# ── Normalization & comparison ──────────────────────────────────────────

def normalize_strings(value, replacements: list[tuple[str, str]], font_urls: bool):
    return _rust('normalize_strings', {'value': value, 'replacements': [list(p) for p in replacements], 'font_urls': font_urls})

def normalize_result(result, out: str, input_path: str, tolerance: dict):
    return _rust('normalize_result', {'result': result, 'out': out, 'input_path': input_path, 'tolerance': tolerance})

def _drop_pointer(value, parts):
    return _rust('drop_pointer', {'value': value, 'parts': list(parts)})

class Diff:
    def __init__(self): self.items: list[str] = []
    def add(self, pointer: str, message: str) -> None: self.items.append(f'{pointer or "/"}: {message}')

def compare_raster(exp_path, act_path, rule, pointer, diff):
    diff.items.extend(_rust('compare_raster', {
        'exp_path': str(exp_path), 'act_path': str(act_path), 'rule': rule, 'pointer': pointer})['diffs'])

def compare_font(exp: bytes, act: bytes, pointer, diff):
    from fontTools.ttLib import TTFont
    def _sig(data: bytes) -> dict:
        font, names = TTFont(io.BytesIO(data)), {}
        for rec in font['name'].names:
            if rec.nameID in (1, 2) and rec.isUnicode():
                names.setdefault(rec.nameID, str(rec))
        return {'family': names.get(1, ''), 'subfamily': names.get(2, ''),
                'codepoints': sorted(font.getBestCmap() or {})}
    diff.items.extend(_rust('compare_font_signatures', {
        'exp_sig': _sig(exp), 'act_sig': _sig(act), 'pointer': pointer})['diffs'])

def canonical_xml(data: bytes, masked: list[str]) -> str:
    from lxml import etree
    root = etree.fromstring(data, etree.XMLParser(remove_blank_text=True, resolve_entities=False, no_network=True))
    for tag in masked:
        for node in root.iter(tag):
            node.text = '{masked}'
    return etree.canonicalize(etree.tostring(root, encoding='unicode'), strip_text=True)

def compare_package(exp: bytes, act: bytes, rule, pointer, diff):
    with zipfile.ZipFile(io.BytesIO(exp)) as ez, zipfile.ZipFile(io.BytesIO(act)) as az:
        ep = {n: ez.read(n) for n in ez.namelist() if not n.endswith('/')}
        ap = {n: az.read(n) for n in az.namelist() if not n.endswith('/')}
    for name in sorted(set(ep) - set(ap)): diff.add(f'{pointer}!/{name}', 'part missing')
    for name in sorted(set(ap) - set(ep)): diff.add(f'{pointer}!/{name}', 'unexpected part')
    masked = rule.get('maskedElements', [])
    for name in sorted(set(ep) & set(ap)):
        ptr, ext = f'{pointer}!/{name}', os.path.splitext(name)[1].lower()
        if ext in ('.xml', '.rels'):
            diff.items.extend(_rust('diff_canonical_xml', {
                'exp_xml': canonical_xml(ep[name], masked), 'act_xml': canonical_xml(ap[name], masked), 'pointer': ptr})['diffs'])
        elif ext in ('.xlsx', '.docx', '.pptx'): compare_package(ep[name], ap[name], rule, ptr, diff)
        elif ext == '.fntdata': compare_font(ep[name], ap[name], ptr, diff)
        elif hashlib.sha256(ep[name]).digest() != hashlib.sha256(ap[name]).digest(): diff.add(ptr, 'binary part bytes differ')

def _apply_ooxml_pairs(ooxml_pairs, ooxml_rule, diff: Diff) -> None:
    for ptr, exp_path, act_path in ooxml_pairs:
        with open(exp_path, 'rb') as e, open(act_path, 'rb') as a:
            compare_package(e.read(), a.read(), ooxml_rule, ptr, diff)

def compare_value(exp, act, pointer, ctx, diff):
    res = _rust('compare_value', {'exp': exp, 'act': act, 'pointer': pointer, 'ctx': ctx})
    diff.items.extend(res['diffs'])
    if res['ooxml_pairs']:
        _apply_ooxml_pairs(res['ooxml_pairs'], ctx['rules']['ooxml'], diff)


# ── Corpus model & CLI ──────────────────────────────────────────────────

def case_paths(case: dict, private_root: str) -> tuple[str, str]:
    inp, exp = _rust('case_paths', {'case': case, 'private_root': private_root, 'corpus': str(CORPUS)})
    return inp, exp

def run_operation(impl_cmd: str | None, op: dict, input_path: str, out: str) -> None:
    os.makedirs(out, exist_ok=True)
    if impl_cmd is None:
        run_python_operation(op['op'], input_path, out, op.get('params', {}))
        return
    params = json.dumps(op.get('params', {}), sort_keys=True)
    argv = [part.format(op=op['op'], input=input_path, out=out, params=params) for part in shlex.split(impl_cmd)]
    completed = subprocess.run(argv, capture_output=True, text=True)
    if completed.returncode != 0:
        raise RuntimeError(f'implementation exited {completed.returncode}: {completed.stderr.strip()[-2000:]}')

def normalized_output(out: str, input_path: str, tolerance: dict):
    return normalize_result(load_json(os.path.join(out, 'result.json')), out, input_path, tolerance)

def select_cases(manifest: dict, only: list[str]) -> list[dict]:
    return _rust('select_cases', {'manifest': manifest, 'only': list(only)})

def _produce_case(case, op, impl_cmd, private_root, work):
    input_path, _ = case_paths(case, private_root)
    out = os.path.join(work, case['id'], op['key'])
    if os.path.exists(out): shutil.rmtree(out)
    started = time.monotonic()
    run_operation(impl_cmd, op, input_path, out)
    return out, time.monotonic() - started

def compare_case_op(case, op, actual_dir, private_root, tolerances) -> list[str]:
    res = _rust('compare_case_op', {
        'case': case, 'op': op, 'actual_dir': actual_dir, 'private_root': private_root,
        'corpus': str(CORPUS), 'tolerances': tolerances})
    diff = Diff()
    diff.items.extend(res['diffs'])
    if res['ooxml_pairs']:
        _apply_ooxml_pairs(res['ooxml_pairs'], tolerances['rules']['ooxml'], diff)
    return diff.items

def availability(case, private_root) -> str | None:
    return _rust('availability', {'case': case, 'private_root': private_root, 'corpus': str(CORPUS)})

def validate_manifest(manifest: dict, tolerances: dict) -> list[str]:
    return _rust('validate_manifest', {
        'manifest': manifest, 'tolerances': tolerances,
        'known_operations': list(PYTHON_OPERATIONS), 'manifest_schema': MANIFEST_SCHEMA})

def run_check(args, *, produce_only=False, actual_root=None) -> int:
    manifest, tolerances, private_root = load_json(MANIFEST), load_tolerances(), args.private_root
    work = actual_root or args.out or tempfile.mkdtemp(prefix='golden-documents-')
    report = {'implementation': args.impl_cmd or 'python (in-process)', 'cases': []}
    for case in select_cases(manifest, args.case):
        reason = availability(case, private_root)
        entry = {'id': case['id'], 'visibility': case['visibility'], 'operations': []}
        report['cases'].append(entry)
        if reason is not None:
            entry['status'], entry['reason'] = 'unavailable', reason
            hard = case['visibility'] == 'public' or args.require_private
            print(f'{"FAIL" if hard else "SKIP"} {case["id"]}: {reason}')
            continue
        for op in case['operations']:
            item = {'key': op['key']}
            entry['operations'].append(item)
            actual_dir = os.path.join(work, case['id'], op['key'])
            try:
                if actual_root is None:
                    _, item['seconds'] = _produce_case(case, op, args.impl_cmd, private_root, work)
                if produce_only:
                    item['status'] = 'produced'
                    continue
                diffs = compare_case_op(case, op, actual_dir, private_root, tolerances)
            except Exception as error:
                diffs = [f'/: implementation failed: {type(error).__name__}: {error}']
            item['status'], item['diffs'] = ('pass' if not diffs else 'fail'), diffs
            print(f'{"PASS" if not diffs else "FAIL"} {case["id"]} {op["key"]}'
                  + (f' ({item["seconds"]:.1f}s)' if 'seconds' in item else ''))
            for line in diffs: print(f'    {line}')
    out = _rust('summarize_check', {
        'report': report, 'work': work, 'report_path': args.report, 'require_private': args.require_private})
    print(out['summary'])
    return int(out['exit_code'])

def run_freeze(args) -> int:
    manifest, tolerances, private_root = load_json(MANIFEST), load_tolerances(), args.private_root
    work = tempfile.mkdtemp(prefix='golden-documents-freeze-')
    for case in select_cases(manifest, args.case):
        input_path, expected_root = case_paths(case, private_root)
        if not os.path.exists(input_path):
            print(f'SKIP {case["id"]}: input absent ({input_path})')
            continue
        case['inputSha256'], case['inputBytes'] = tree_digest(input_path)
        for op in case['operations']:
            out, seconds = _produce_case(case, op, None, private_root, work)
            res = _rust('freeze_op', {
                'out': out, 'target': os.path.join(expected_root, op['key']),
                'input_path': input_path, 'tolerance': tolerances['operations'].get(op['op'], {})})
            op['outputSha256'] = res['outputSha256']
            print(f'FROZE {case["id"]} {op["key"]} ({seconds:.1f}s)')
    write_json(MANIFEST, manifest)
    shutil.rmtree(work, ignore_errors=True)
    return 0

def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    sub = parser.add_subparsers(dest='command', required=True)
    for name in ('check', 'produce', 'compare', 'freeze'):
        cmd = sub.add_parser(name)
        cmd.add_argument('--case', action='append', default=[], help='case id glob (repeatable)')
        cmd.add_argument('--private-root', default=default_private_root())
        if name != 'freeze':
            for flag in ('--impl-cmd', '--out', '--report'): cmd.add_argument(flag, default=None)
            cmd.add_argument('--require-private', action='store_true')
    impl = sub.add_parser('python-impl')
    for arg in ('op', 'input', 'out', 'params'): impl.add_argument(arg)
    args = parser.parse_args(argv)
    if args.command == 'python-impl':
        run_python_operation(args.op, args.input, args.out, json.loads(args.params))
        return 0
    problems = validate_manifest(load_json(MANIFEST), load_tolerances())
    if problems:
        print('\n'.join(problems), file=sys.stderr)
        return 2
    if args.command == 'freeze': return run_freeze(args)
    if args.command == 'compare':
        if not args.out: parser.error('compare needs --out <produced outputs>')
        return run_check(args, actual_root=args.out)
    return run_check(args, produce_only=args.command == 'produce')

if __name__ == '__main__':
    sys.exit(main())
