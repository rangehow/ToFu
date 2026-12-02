"""MCP stdio composition: upstream project tools plus typed artifact export."""
from __future__ import annotations

import asyncio
from contextlib import asynccontextmanager
import logging
import os

from mcp.server.lowlevel import Server
from mcp.server.stdio import stdio_server
from mcp.types import CallToolResult, PaginatedRequestParams, ListToolsResult, TextContent, Tool, ToolAnnotations

from . import __version__, _ops_rust_bridge as _ops_bridge
from .contract import ExportError, schema
from .export import ExportStore
from .transport import OverleafTransport

logger = logging.getLogger(__name__)


def export_tools() -> list[Tool]:
    return [Tool(name=row['name'], description=row['description'],
                 inputSchema=row['inputSchema'], outputSchema=row['outputSchema'],
                 annotations=ToolAnnotations(**row['annotations']), _meta=row['_meta'])
            for row in _ops_bridge.call('overleaf_mcp.server_export_tool_specs', {})]


def create_server(store: ExportStore, upstream, *, writes=None, git_operations=None) -> Server:
    from .git_operations import GitOperations, git_tools
    if writes is None and upstream is not None:
        from .writes import upstream_writes
        writes = upstream_writes(upstream)
    if git_operations is None:
        git_operations = getattr(upstream, '_tofu_git_operations', None) or GitOperations()
        if upstream is not None:
            upstream._tofu_git_operations = git_operations
    roles = {row['name']: role for role, row in schema()['x-mcp-tools'].items()}

    async def list_tools(ctx, params):
        legacy = await upstream.handle_list_tools(ctx, params)
        if any(tool.name in roles for tool in legacy.tools):
            raise ExportError('export_tool_collision')
        project_tools = writes.tools(legacy.tools) if writes is not None else legacy.tools
        return ListToolsResult(tools=[*project_tools, *export_tools()])

    async def call_tool(ctx, params):
        role = roles.get(params.name)
        from .writes import WriteError, contract as write_contract
        file_write = writes is not None and params.name in write_contract()['x-mcp-write-tools']
        git_operation = params.name in git_tools()
        if role is None and not git_operation:
            legacy = await upstream.handle_list_tools(ctx, PaginatedRequestParams())
            if not any(tool.name == params.name for tool in legacy.tools):
                return CallToolResult(content=[TextContent(
                    type='text', text='Unknown tool: ' + params.name)], is_error=True)
            return await upstream.handle_call_tool(ctx, params)
        try:
            args = params.arguments or {}
            if git_operation:
                result = await git_operations.invoke(params.name, args)
                if not file_write:
                    return CallToolResult(content=[TextContent(type='text', text=result)])
            elif role == 'build':
                result = await store.build(args)
            elif role == 'read':
                result = store.read(args)
            else:
                result = store.release(args)
            return CallToolResult(content=[TextContent(type='text', text=result['output'] if file_write else 'Paper artifact result')],
                                  structured_content=result)
        except (ExportError, WriteError) as exc:
            err = _ops_bridge.call('overleaf_mcp.server_format_error', {
                'kind': 'export_or_write', 'code': str(exc),
                'file_write': file_write, 'git_operation': git_operation,
            })
        except TimeoutError:
            err = _ops_bridge.call('overleaf_mcp.server_format_error', {
                'kind': 'timeout', 'file_write': file_write, 'git_operation': git_operation,
            })
        except Exception as exc:
            err = _ops_bridge.call('overleaf_mcp.server_format_error', {
                'kind': 'unexpected', 'file_write': file_write, 'git_operation': git_operation,
            })
            logger.warning('Overleaf %s failed (%s)', err['log_kind'], type(exc).__name__)
        return CallToolResult(content=[TextContent(type='text', text=err['text'])], is_error=True)

    @asynccontextmanager
    async def lifespan(_server):
        async with git_operations.session():
            yield {}

    return Server('tofu-overleaf-mcp', version=__version__, lifespan=lifespan,
                  on_list_tools=list_tools, on_call_tool=call_tool)


def main():
    from overleaf_mcp import server as upstream
    from overleaf_mcp.compile import _headers
    from overleaf_mcp.config import OVERLEAF_BASE_URL

    logging.basicConfig(level=logging.INFO)
    origins = tuple(_ops_bridge.call('overleaf_mcp.server_parse_origins', {
        'raw': os.environ.get('TOFU_OVERLEAF_OUTPUT_ORIGINS', 'https://compiles.overleaf.com'),
    }))

    async def run():
        from .git_operations import GitOperations
        from .git_resources import probe_budget
        budget = probe_budget()
        logger.info('Overleaf Git launch budget: %s', budget.report())
        async with ExportStore(OverleafTransport(OVERLEAF_BASE_URL, _headers,
                                               output_origins=origins)) as store:
            operations = getattr(upstream, '_tofu_git_operations', None) or GitOperations(budget=budget)
            server = create_server(store, upstream, git_operations=operations)
            async with stdio_server() as (reader, writer):
                await server.run(reader, writer, server.create_initialization_options())

    asyncio.run(run())


if __name__ == '__main__':
    main()
