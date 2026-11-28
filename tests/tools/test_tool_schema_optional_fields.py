"""Model-facing schemas omit tuning defaults; old calls still admit them."""
import pytest

pytestmark = pytest.mark.unit

from lib.tools.registry import ToolContext, assemble_tool_list
from lib.tools.contracts import ToolContractError, adapt_legacy_tool_contract
from lib.tools.gateway import execute_schema

RETIRED = {
    'execute': ('execution', {'calls': [{'name': 'read_files', 'arguments': {}}],
                              'execution': 'sequential'}),
    'edit_file': ('atomic', {'edits': [{'anchor': 'a', 'content': 'b'}], 'atomic': False}),
    'search_memories': ('top_k', {'query': 'x', 'top_k': 5}),
    'search_skills': ('limit', {'query': 'x', 'limit': 3}),
    'read_tool_artifact': ('limit', {'artifact_ref': 'a' * 8, 'limit': 16}),
    'search_tool_artifact': ('limit', {'artifact_ref': 'a' * 8, 'query': 'x', 'limit': 2}),
    'timer_create': ('poll_interval', {'continuation_message': 'continue',
                                      'condition_command': 'true',
                                      'poll_interval': 10}),
}


def _schemas():
    ctx = ToolContext(cfg={}, task_id='audit', project_path='/tmp/a',
                      project_enabled=True, search_mode='multi', search_enabled=True,
                      fetch_enabled=True, code_exec_enabled=True, browser_enabled=True,
                      desktop_enabled=True, image_gen_enabled=True,
                      human_guidance_enabled=True, scheduler_enabled=True,
                      messages=[{'role': 'user', 'content': 'work'}])
    tools, _ = assemble_tool_list(ctx)
    by_name = {tool['function']['name']: tool for tool in tools}
    by_name['execute'] = execute_schema()
    return by_name


@pytest.mark.parametrize('name,field,arguments', [
    (name, field, arguments) for name, (field, arguments) in RETIRED.items()])
def test_retired_tuning_field_is_hidden_but_still_admitted(name, field, arguments):
    schema = _schemas()[name]
    parameters = schema['function']['parameters']
    assert field not in parameters['properties']
    assert adapt_legacy_tool_contract(schema).validate_arguments(arguments)[field] == arguments[field]


def test_truly_unknown_argument_still_fails_closed():
    schema = execute_schema()
    with pytest.raises(ToolContractError):
        adapt_legacy_tool_contract(schema).validate_arguments(
            {'calls': [], 'not_a_field': 1})
