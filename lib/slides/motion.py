"""lib/slides/motion.py — PPTD semantic motion → PresentationML timing/transitions (single-path pure Rust)."""

from __future__ import annotations

from lib.slides._rust_bridge import call as _rust_call

__all__ = ['MOTION_KEYS', 'validate_page_motion', 'motion_targets',
           'apply_deck_motion']

MOTION_KEYS = ('reveal', 'emphasize', 'continues')
MORPH_NAME_PREFIX = '!!'

_NS_P = 'http://schemas.openxmlformats.org/presentationml/2006/main'
_NS_A = 'http://schemas.openxmlformats.org/drawingml/2006/main'
_NS_MC = 'http://schemas.openxmlformats.org/markup-compatibility/2006'


def motion_targets(elements, target: str, *, emphasis: bool = False) -> list:
    """The elementIds a motion target names, in page order ([] = unknown)."""
    return list(_rust_call('slides_motion_targets', {
        'elements': list(elements or []),
        'target': str(target or ''),
        'emphasis': bool(emphasis),
    }, sanitize=True))


def validate_page_motion(motion, elements, *, where: str) -> list:
    """Findings for one page's ``motion`` mapping (empty = clean)."""
    return list(_rust_call('slides_motion_validate_page', {
        'motion': motion,
        'elements': list(elements or []),
        'where': str(where or 'page'),
    }, sanitize=True))


def _q(tag: str) -> str:
    prefix, local = tag.split(':')
    return '{%s}%s' % ({'p': _NS_P, 'a': _NS_A}[prefix], local)


def _xml(text: str):
    from lxml import etree
    return etree.fromstring(text)


def _paragraph_indices(shape_element) -> list:
    """Indices of the txBody paragraphs that carry visible text."""
    body = shape_element.find(_q('p:txBody'))
    if body is None:
        return []
    out = []
    for index, para in enumerate(body.findall(_q('a:p'))):
        if ''.join(t.text or '' for t in para.iter(_q('a:t'))).strip():
            out.append(index)
    return out


def _insert_after_header(slide_element, node) -> None:
    """Place ``node`` in CT_Slide order: cSld, clrMapOvr, transition, timing."""
    anchor = None
    for child in slide_element:
        if child.tag in (_q('p:cSld'), _q('p:clrMapOvr'),
                         _q('p:transition'), _q('p:timing'),
                         '{%s}AlternateContent' % _NS_MC):
            anchor = child
    if anchor is None:
        raise ValueError('slide has no cSld anchor for motion')
    anchor.addnext(node)


def apply_deck_motion(slides: list, *, transitions: bool) -> dict:
    """Write Rust-compiled transitions and build timing onto exported slides."""
    sp_tag = _q('p:sp')
    slide_specs = []
    for _slide, page, shapes_by_id in slides:
        desc_map = {}
        for eid, shapes in shapes_by_id.items():
            desc_map[eid] = [
                {
                    'spid': int(shape.shape_id),
                    'is_sp': bool(shape._element.tag == sp_tag),
                    'paragraphs': (
                        _paragraph_indices(shape._element)
                        if shape._element.tag == sp_tag else []
                    ),
                }
                for shape in shapes
            ]
        slide_specs.append({
            'motion': page.motion,
            'elements': [{'elementId': el.get('elementId')}
                         for el in (page.elements or []) if isinstance(el, dict)],
            'shapes_by_id': desc_map,
        })

    plan = _rust_call('slides_motion_build_deck_plan', {
        'slides': slide_specs,
        'transitions': bool(transitions),
    }, sanitize=True)

    for index, ((slide, _page, shapes_by_id), spec) in enumerate(
        zip(slides, plan['slides'])
    ):
        if spec.get('continues') and index > 0:
            previous = slides[index - 1][2]
            for element_id in spec.get('morph_shared_ids') or []:
                for shape in (shapes_by_id.get(element_id, [])
                              + previous.get(element_id, [])):
                    shape.name = MORPH_NAME_PREFIX + element_id
        root = slide._element
        if spec.get('transition_xml'):
            _insert_after_header(root, _xml(spec['transition_xml']))
        if spec.get('timing_xml'):
            _insert_after_header(root, _xml(spec['timing_xml']))
    return dict(plan['summary'])
