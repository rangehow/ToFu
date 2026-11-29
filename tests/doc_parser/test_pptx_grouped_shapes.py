"""PPTX groups retain their real text, tables and source order on every reader."""

import io
import sys

import pytest

pytestmark = pytest.mark.unit


@pytest.fixture
def grouped_pptx():
    pptx = pytest.importorskip('pptx')
    from pptx.enum.shapes import MSO_CONNECTOR
    from pptx.util import Inches

    presentation = pptx.Presentation()
    slide = presentation.slides.add_slide(presentation.slide_layouts[6])

    def textbox(shapes, value):
        shape = shapes.add_textbox(Inches(1), Inches(1), Inches(3), Inches(.5))
        shape.text = value

    textbox(slide.shapes, 'TOP_BEFORE')
    group = slide.shapes.add_group_shape()
    textbox(group.shapes, 'GROUP_FIRST')
    textbox(group.shapes, 'REPEATED_VALUE')
    group.shapes.add_group_shape()  # An empty group must not affect its siblings.
    nested = group.shapes.add_group_shape()
    textbox(nested.shapes, 'NESTED_TEXT')
    textbox(nested.shapes, 'REPEATED_VALUE')
    # GroupShapes has no public add_table; move a genuine table XML element
    # into the nested group, matching how PowerPoint stores grouped tables.
    table_shape = slide.shapes.add_table(2, 1, Inches(1), Inches(1), Inches(3), Inches(1))
    table_shape.table.cell(0, 0).text = 'TABLE_HEADER'
    table_shape.table.cell(1, 0).text = 'TABLE_BODY'
    nested._element.append(table_shape._element)
    group.shapes.add_connector(MSO_CONNECTOR.STRAIGHT, 0, 0, Inches(1), Inches(1))
    textbox(group.shapes, 'GROUP_LAST')
    textbox(slide.shapes, 'TOP_AFTER')
    second = presentation.slides.add_slide(presentation.slide_layouts[6])
    textbox(second.shapes, 'SECOND_SLIDE')
    data = io.BytesIO()
    presentation.save(data)
    return data.getvalue()


def _assert_group_content(text):
    expected_order = (
        'TOP_BEFORE', 'GROUP_FIRST', 'REPEATED_VALUE', 'NESTED_TEXT',
        'REPEATED_VALUE', 'TABLE_HEADER', 'TABLE_BODY', 'GROUP_LAST',
        'TOP_AFTER', 'SECOND_SLIDE',
    )
    position = -1
    for marker in expected_order:
        position = text.find(marker, position + 1)
        assert position >= 0, (marker, text)
    assert text.count('REPEATED_VALUE') == 2


@pytest.mark.parametrize('consumer', ['parser', 'local', 'knowledge'])
def test_grouped_pptx_is_complete_for_each_reader(grouped_pptx, tmp_path, consumer):
    if consumer == 'parser':
        from lib.doc_parser import extract_document_text
        result = extract_document_text(grouped_pptx, 'synthetic.pptx')
        assert result['method'] == 'python-pptx'
        assert result['totalPages'] == 2
        assert result['warnings'] == []
        assert result['textLength'] == len(result['text'])
        assert '## Slide 1/2' in result['text'] and '## Slide 2/2' in result['text']
        assert '\n\n---\n\n' in result['text']
        _assert_group_content(result['text'])
    elif consumer == 'local':
        from lib.file_reader import read_local_file
        path = tmp_path / 'synthetic.pptx'
        path.write_bytes(grouped_pptx)
        local = read_local_file(str(path))
        assert local.startswith('Document:')
        _assert_group_content(local)
    else:
        from lib.knowledge.asset_spool import close_extracted_assets
        from lib.knowledge.ingest import extract
        knowledge = extract(grouped_pptx, 'synthetic.pptx')
        try:
            assert knowledge['kind'] == '.pptx'
            assert knowledge['method'] == 'python-pptx'
            assert knowledge['warnings'] == []
            _assert_group_content(knowledge['text'])
        finally:
            close_extracted_assets(knowledge)


def test_group_only_deck_returns_source_text_not_just_slide_heading(tmp_path):
    pptx = pytest.importorskip('pptx')
    from pptx.util import Inches
    from lib.doc_parser import extract_document_text
    from lib.file_reader import read_local_file
    from lib.knowledge.asset_spool import close_extracted_assets
    from lib.knowledge.ingest import extract

    presentation = pptx.Presentation()
    slide = presentation.slides.add_slide(presentation.slide_layouts[6])
    group = slide.shapes.add_group_shape()
    group.shapes.add_textbox(Inches(1), Inches(1), Inches(3), Inches(1)).text = 'GROUP_ONLY_SOURCE'
    data = io.BytesIO()
    presentation.save(data)
    raw = data.getvalue()
    result = extract_document_text(raw, 'group-only.pptx')
    assert result['text'] == '## Slide 1/1\nGROUP_ONLY_SOURCE'
    assert result['warnings'] == []
    path = tmp_path / 'group-only.pptx'
    path.write_bytes(raw)
    assert 'GROUP_ONLY_SOURCE' in read_local_file(str(path))
    knowledge = extract(raw, path.name)
    try:
        assert knowledge['text'] == result['text']
    finally:
        close_extracted_assets(knowledge)


def test_ungrouped_pptx_keeps_existing_body_and_metadata():
    pptx = pytest.importorskip('pptx')
    from pptx.util import Inches
    from lib.doc_parser import extract_document_text

    presentation = pptx.Presentation()
    slide = presentation.slides.add_slide(presentation.slide_layouts[6])
    slide.shapes.add_textbox(Inches(1), Inches(1), Inches(3), Inches(1)).text = 'UNCHANGED'
    data = io.BytesIO()
    presentation.save(data)
    result = extract_document_text(data.getvalue(), 'ungrouped.pptx')
    assert result['text'] == '## Slide 1/1\nUNCHANGED'
    assert result['totalPages'] == 1 and result['warnings'] == []


def test_grouped_pptx_explicit_limit_remains_an_honest_slide_cut(grouped_pptx):
    from lib.doc_parser import extract_document_text

    result = extract_document_text(grouped_pptx, 'synthetic.pptx', max_chars=1)
    assert 'GROUP_FIRST' not in result['text']
    assert 'truncated' in result['text']
    assert result['warnings'] and '2' in result['warnings'][0]
    assert result['totalPages'] == 2


def test_corrupt_and_unavailable_pptx_remain_errors(grouped_pptx, tmp_path, monkeypatch):
    from lib.doc_parser import extract_document_text
    from lib.file_reader import read_local_file

    path = tmp_path / 'invalid.pptx'
    path.write_bytes(b'PK\x03\x04synthetic invalid package')
    assert extract_document_text(path.read_bytes(), path.name)['method'] == 'error'
    assert read_local_file(str(path)).startswith('Error:')
    path.write_bytes(grouped_pptx)
    monkeypatch.setitem(sys.modules, 'pptx', None)
    assert extract_document_text(grouped_pptx, path.name)['method'] == 'unavailable'
    assert read_local_file(str(path)).startswith('Error:')


def test_group_traversal_failure_remains_a_failure(grouped_pptx, tmp_path, monkeypatch):
    from pptx.shapes.group import GroupShape
    from lib.doc_parser import extract_document_text
    from lib.file_reader import read_local_file
    from lib.knowledge.ingest import extract

    def fail_group(_shape):
        raise OSError('synthetic group traversal failure')

    monkeypatch.setattr(GroupShape, 'shapes', property(fail_group))
    with pytest.raises(OSError, match='synthetic group traversal failure'):
        extract_document_text(grouped_pptx, 'synthetic.pptx')
    path = tmp_path / 'synthetic.pptx'
    path.write_bytes(grouped_pptx)
    assert read_local_file(str(path)).startswith('Error: Document parsing failed:')
    with pytest.raises(OSError, match='synthetic group traversal failure'):
        extract(grouped_pptx, 'synthetic.pptx')


def test_adjacent_office_types_keep_real_text():
    docx = pytest.importorskip('docx')
    openpyxl = pytest.importorskip('openpyxl')
    from lib.doc_parser import extract_document_text

    document = docx.Document()
    document.add_paragraph('DOCX_CONTROL')
    data = io.BytesIO()
    document.save(data)
    word = extract_document_text(data.getvalue(), 'control.docx')
    assert 'DOCX_CONTROL' in word['text'] and word['warnings'] == []

    workbook = openpyxl.Workbook()
    workbook.active.append(['XLSX_CONTROL'])
    data = io.BytesIO()
    workbook.save(data)
    workbook.close()
    excel = extract_document_text(data.getvalue(), 'control.xlsx')
    assert 'XLSX_CONTROL' in excel['text'] and excel['warnings'] == []
