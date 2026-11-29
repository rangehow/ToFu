"""Visual-only PPTX files never fabricate searchable slide-title text."""
import hashlib
import io
import json

import pytest

pytestmark = pytest.mark.unit


def _presentation(*, image=True, text=None, second_text=None):
    pptx = pytest.importorskip('pptx')
    from pptx.enum.shapes import MSO_CONNECTOR
    from pptx.util import Inches
    prs = pptx.Presentation()
    slide = prs.slides.add_slide(prs.slide_layouts[6])
    group = slide.shapes.add_group_shape()
    group.shapes.add_connector(MSO_CONNECTOR.STRAIGHT, 0, 0, Inches(1), Inches(1))
    png = b''
    if image:
        from PIL import Image, ImageDraw
        canvas = Image.new('RGB', (160, 100), 'white')
        ImageDraw.Draw(canvas).text((8, 8), 'PIXELS ONLY', fill='black')
        data = io.BytesIO()
        canvas.save(data, format='PNG')
        png = data.getvalue()
        picture = slide.shapes.add_picture(io.BytesIO(png), Inches(1), Inches(1))
        group._element.append(picture._element)
    if text is not None:
        group.shapes.add_textbox(Inches(1), Inches(1), Inches(3), Inches(1)).text = text
    if second_text is not None:
        slide = prs.slides.add_slide(prs.slide_layouts[6])
        slide.shapes.add_textbox(Inches(1), Inches(1), Inches(3), Inches(1)).text = second_text
    data = io.BytesIO()
    prs.save(data)
    raw = data.getvalue()
    if text is None:
        # Verify the saved package, not only the in-memory authoring objects.
        reloaded = pptx.Presentation(io.BytesIO(raw))
        children = reloaded.slides[0].shapes[0].shapes
        assert children and all(not shape.has_text_frame and not shape.has_table for shape in children)
    return raw, png


def _assert_no_text_warning(warnings):
    assert any('no extractable text' in warning.lower() for warning in warnings), warnings


@pytest.mark.parametrize('consumer', ['parser', 'local', 'knowledge'])
def test_image_only_group_is_not_fake_success(tmp_path, consumer):
    from lib.doc_parser import extract_document_text
    raw, png = _presentation()
    if consumer == 'parser':
        result = extract_document_text(raw, 'visual.pptx')
        assert result['text'] == '' and result['textLength'] == 0
        assert result['totalPages'] == 1
        _assert_no_text_warning(result['warnings'])
    elif consumer == 'local':
        from lib.file_reader import read_local_file
        path = tmp_path / 'visual.pptx'
        path.write_bytes(raw)
        result = read_local_file(str(path))
        assert result.startswith('Error:') and 'No text' in result
    else:
        from lib.knowledge.asset_spool import close_extracted_assets
        from lib.knowledge.ingest import extract
        result = extract(raw, 'visual.pptx')
        try:
            assert result['text'] == '' and result['method'] == 'pptx-visual-local'
            _assert_no_text_warning(result['warnings'])
            assert len(result['assets']) == 1
            assert result['assets'][0]['raw'] == png
        finally:
            close_extracted_assets(result)


def test_absolute_file_tool_reports_visual_only_pptx_as_error(tmp_path, monkeypatch):
    # Keep this synthetic reader test independent of host proc/cgroup contents.
    import runtime_guards
    monkeypatch.setattr(runtime_guards, '_cgroup_cpu_count', lambda: None)
    monkeypatch.setattr(runtime_guards, '_host_memory_bytes', lambda: (None, None))
    monkeypatch.setattr(runtime_guards, '_cgroup_memory_bytes', lambda: (None, None))
    from lib.project_mod.read_tools import tool_read_files
    raw, _ = _presentation()
    path = tmp_path / 'visual.pptx'
    path.write_bytes(raw)
    items = []
    result = tool_read_files(None, [{'path': str(path), 'start_line': 1, 'end_line': 1}],
                             result_items=items)
    assert result.startswith('Error:') and 'No text' in result
    assert len(items) == 1 and items[0]['status'] == 'error'
    assert items[0]['requestedRange'] == {'startLine': 1, 'endLine': 1}


def test_mixed_visual_and_text_slides_keep_both_and_report_empty_page(tmp_path):
    from lib.doc_parser import extract_document_text
    from lib.file_reader import read_local_file
    from lib.knowledge.asset_spool import close_extracted_assets
    from lib.knowledge.ingest import extract
    raw, png = _presentation(second_text='REAL_SLIDE_TEXT')
    result = extract_document_text(raw, 'mixed.pptx')
    assert 'REAL_SLIDE_TEXT' in result['text']
    assert 'PIXELS ONLY' not in result['text']
    assert any('slide 1/2' in warning.lower() and 'no extractable text' in warning.lower()
               for warning in result['warnings']), result['warnings']
    path = tmp_path / 'mixed.pptx'
    path.write_bytes(raw)
    local = read_local_file(str(path))
    assert local.startswith('Document:') and 'REAL_SLIDE_TEXT' in local
    assert 'No extractable text' in local
    result = extract(raw, 'mixed.pptx')
    try:
        assert 'REAL_SLIDE_TEXT' in result['text']
        _assert_no_text_warning(result['warnings'])
        assert len(result['assets']) == 1 and result['assets'][0]['raw'] == png
    finally:
        close_extracted_assets(result)


def test_image_and_source_text_on_same_slide_are_both_preserved():
    from lib.doc_parser import extract_document_text
    from lib.knowledge.asset_spool import close_extracted_assets
    from lib.knowledge.ingest import extract
    raw, png = _presentation(text='REAL_GROUP_TEXT')
    result = extract_document_text(raw, 'mixed-slide.pptx')
    assert 'REAL_GROUP_TEXT' in result['text'] and not result['warnings']
    parsed = extract(raw, 'mixed-slide.pptx')
    try:
        assert 'REAL_GROUP_TEXT' in parsed['text'] and not parsed['warnings']
        assert len(parsed['assets']) == 1 and parsed['assets'][0]['raw'] == png
    finally:
        close_extracted_assets(parsed)


def test_shape_only_without_visual_evidence_is_refused(tmp_path):
    from lib.doc_parser import extract_document_text
    from lib.file_reader import read_local_file
    from lib.knowledge.ingest import KnowledgeIngestError, extract
    raw, _ = _presentation(image=False)
    result = extract_document_text(raw, 'shape.pptx')
    assert result['text'] == '' and result['textLength'] == 0
    _assert_no_text_warning(result['warnings'])
    path = tmp_path / 'shape.pptx'
    path.write_bytes(raw)
    assert read_local_file(str(path)).startswith('Error:')
    with pytest.raises(KnowledgeIngestError):
        extract(raw, 'shape.pptx')


def test_empty_deck_reports_no_extracted_text():
    pptx = pytest.importorskip('pptx')
    from lib.doc_parser import extract_document_text
    data = io.BytesIO()
    pptx.Presentation().save(data)
    result = extract_document_text(data.getvalue(), 'empty.pptx')
    assert result['text'] == '' and result['textLength'] == 0
    assert result['totalPages'] == 0
    _assert_no_text_warning(result['warnings'])


def test_source_text_resembling_a_generated_heading_is_not_rejected():
    from lib.doc_parser import extract_document_text
    raw, _ = _presentation(image=False, text='## Slide 1/1')
    result = extract_document_text(raw, 'source-text.pptx')
    assert result['text'] == '## Slide 1/1\n## Slide 1/1'
    assert result['textLength'] > 0 and result['warnings'] == []


def test_no_visual_assets_does_not_create_empty_knowledge_success(monkeypatch):
    from lib.knowledge import ingest
    from lib.knowledge.asset_spool import OwnedAssetSequence
    raw, _ = _presentation()
    assets = OwnedAssetSequence()
    monkeypatch.setattr(ingest, 'extract_package_assets', lambda _raw: (assets, ['synthetic image error']))
    with pytest.raises(ingest.KnowledgeIngestError):
        ingest.extract(raw, 'visual.pptx')
    assert assets._closed


def test_parser_failure_is_not_hidden_by_visual_fallback(monkeypatch):
    import lib.doc_parser as parser
    from lib.knowledge import ingest
    raw, _ = _presentation()
    monkeypatch.setattr(parser, 'extract_document_text', lambda *a, **k: {
        'method': 'error', 'text': 'synthetic parser failure', 'textLength': 0,
        'warnings': ['synthetic parser failure']})
    def unexpected(_raw):
        raise AssertionError('must not extract visuals after parser failure')
    monkeypatch.setattr(ingest, 'extract_package_assets', unexpected)
    with pytest.raises(ingest.KnowledgeIngestError, match='synthetic parser failure'):
        ingest.extract(raw, 'visual.pptx')


def test_explicit_limit_still_retains_its_truncation_marker():
    from lib.doc_parser import extract_document_text
    raw, _ = _presentation()
    result = extract_document_text(raw, 'visual.pptx', max_chars=1)
    assert 'truncated' in result['text']
    assert any('NOT read' in warning for warning in result['warnings'])


def test_visual_only_knowledge_preparation_keeps_original_asset_and_warning(tmp_path, monkeypatch):
    from lib.knowledge import store
    raw, png = _presentation()

    def save(data, name, *, user_id):
        assert user_id == 17
        path = tmp_path / name
        path.write_bytes(data)
        return path

    monkeypatch.setattr(store, '_write_asset', save)
    monkeypatch.setattr(store, '_write_source', save)
    monkeypatch.setattr(store, '_sync_publication_directories', lambda **_kwargs: None)
    parsed, document, assets, asset_paths, source_path, _publication = store._prepare_document_publication(
        raw, 'visual.pptx', 'synthetic-id', user_id=17, scope='attachment',
        pdf_already_admitted=False, html_projector=None, defer_image_ocr=False,
        previous=None, digest=hashlib.sha256(raw).hexdigest())
    assert parsed['text'] == '' and document['text_chars'] == 0
    assert document['method'] == 'pptx-visual-local'
    _assert_no_text_warning(json.loads(document['warnings_json']))
    assert source_path.read_bytes() == raw
    assert len(assets) == len(asset_paths) == 1 and asset_paths[0].read_bytes() == png
    assert document['chunk_count'] == 1
    assert document['chunks'][0]['assets'][0]['id'] == assets[0]['id']
    assert 'PIXELS ONLY' not in document['chunks'][0]['content']
