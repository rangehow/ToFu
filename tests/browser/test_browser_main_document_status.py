"""Main-document receipts are tied to the exact navigation and extracted DOM."""
import pytest

from tests._browser_extension_probe import run_extension_probe

pytestmark = pytest.mark.unit


@pytest.mark.parametrize('status', [200, 403, 429, 404, 500])
def test_final_main_document_status_excludes_other_tabs_and_resources(status):
    result = run_extension_probe(f'mainDocument:{status}')
    assert result['mainDocument']['status'] == status
    assert result['mainDocument']['retryAfter'] == '60'


def test_redirect_reports_the_final_response_not_the_first_request():
    result = run_extension_probe('mainDocument:redirect')
    assert result['url'] == 'https://example.test/final'
    assert result['mainDocument']['status'] == 429


@pytest.mark.parametrize('scenario', [
    'missing', 'failed', 'redirect-failed', 'same-url-redirect', 'ambiguous',
    'detached', 'loader-changed', 'document-changed',
])
def test_unassociated_or_detached_navigation_is_unknown(scenario):
    result = run_extension_probe(f'mainDocument:{scenario}')
    assert result['mainDocument'] == {'status': None, 'retryAfter': None}
