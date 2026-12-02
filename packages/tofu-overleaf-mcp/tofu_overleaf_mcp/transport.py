"""Cancellable Overleaf HTTP export; one compile and bounded same-build downloads."""
from __future__ import annotations

import httpx

from .contract import ExportError, limit, _export_rpc

OUTPUT_NAMES = {'output.pdf': 'document.pdf', 'output.synctex.gz': 'document.synctex.gz',
                'output.log': 'build.log'}


class OverleafTransport:
    def __init__(self, base_url: str, headers, *, output_origins=(), client_factory=None):
        validated = _export_rpc('overleaf_mcp.transport_validate_origins', {
            'base_url': base_url, 'output_origins': list(output_origins),
        })
        self.base_url = validated['base_url']
        self._origin_list = validated['origin']
        self._output_origins_list = validated['output_origins']
        self.origin = tuple(self._origin_list)
        self.output_origins = {tuple(item) for item in self._output_origins_list}
        self.headers = headers
        self.client_factory = client_factory or (lambda: httpx.AsyncClient(
            timeout=httpx.Timeout(30, read=120), follow_redirects=False,
            limits=httpx.Limits(max_connections=2, max_keepalive_connections=1)))

    def _headers(self, url: str, *, same_origin: bool | None = None) -> dict:
        if same_origin is None:
            same_origin = bool(_export_rpc('overleaf_mcp.transport_check_same_origin',
                                           {'url': url, 'origin': self._origin_list}))
        return {'Accept-Encoding': 'identity', **(self.headers() if same_origin else {})}

    @staticmethod
    async def _body(response, maximum: int) -> bytes:
        output = bytearray()
        if response.headers.get('content-encoding', 'identity').lower() != 'identity':
            raise ExportError('export_encoding')
        async for chunk in response.aiter_raw(chunk_size=limit('transfer_chunk_bytes')):
            if len(output) + len(chunk) > maximum:
                raise ExportError('export_response_limit')
            output.extend(chunk)
        return bytes(output)

    async def _request(self, client, method, url, **kwargs) -> bytes:
        async with client.stream(method, url, headers=self._headers(url, same_origin=True), **kwargs) as response:
            if response.status_code in (401, 403) or response.is_redirect:
                raise ExportError('overleaf_authentication')
            if not response.is_success:
                raise ExportError('overleaf_http')
            return await self._body(response, limit('mcp_export_response_bytes'))

    def _resolve_output(self, raw, project_id: str, build_id: str, name: str,
                        clsi_server_id: str | None, join_base: str | None = None) -> dict:
        if not isinstance(raw, str):
            raise ExportError('export_output_identity')
        payload = {
            'raw': raw, 'base_url': self.base_url, 'origin': self._origin_list,
            'output_origins': self._output_origins_list, 'project_id': project_id,
            'build_id': build_id, 'name': name, 'clsi_server_id': clsi_server_id,
        }
        if join_base is not None:
            payload['join_base'] = join_base
        return _export_rpc('overleaf_mcp.transport_output_url', payload)

    def output_url(self, raw: str, project_id: str, build_id: str, name: str,
                   clsi_server_id: str | None) -> str:
        return self._resolve_output(raw, project_id, build_id, name, clsi_server_id)['url']

    async def compile(self, project_id: str, write_artifact) -> tuple[str, str]:
        async with self.client_factory() as client:
            page_url = self.base_url + '/project/' + project_id
            page_html = (await self._request(client, 'GET', page_url)).decode('utf-8', 'replace')
            csrf = _export_rpc('overleaf_mcp.transport_extract_csrf_token', {'html': page_html})
            async with client.stream('POST', page_url + '/compile', headers={
                    **self._headers(page_url, same_origin=True), 'x-csrf-token': csrf}, json={
                        'check': 'silent', 'draft': False, 'incrementalCompilesEnabled': True,
                        'stopOnFirstError': False}) as response:
                if response.status_code in (401, 403):
                    raise ExportError('overleaf_authentication')
                if not response.is_success:
                    raise ExportError('overleaf_compile_http')
                raw = await self._body(response, limit('mcp_export_response_bytes'))
            plan = _export_rpc('overleaf_mcp.transport_parse_compile_response', {
                'raw_json': raw.decode('utf-8', 'replace'), 'base_url': self.base_url,
                'origin': self._origin_list, 'output_origins': self._output_origins_list,
                'project_id': project_id,
            })
            build_id, status, clsi = plan['build_id'], plan['status'], plan['clsi_server_id']
            for item in plan['downloads']:
                name, url, same_origin = item['remote_name'], item['url'], item['same_origin']
                for redirect in range(4):
                    async with client.stream('GET', url, headers=self._headers(url, same_origin=same_origin)) as response:
                        if response.is_redirect:
                            if redirect == 3:
                                raise ExportError('export_redirect_limit')
                            resolved = self._resolve_output(
                                response.headers.get('location', ''), project_id, build_id, name, clsi, join_base=url)
                            url, same_origin = resolved['url'], resolved['same_origin']
                            continue
                        if not response.is_success:
                            raise ExportError('overleaf_artifact_http')
                        if response.headers.get('content-encoding', 'identity').lower() != 'identity':
                            raise ExportError('export_encoding')
                        await write_artifact(item['artifact_name'], response.aiter_raw(
                            chunk_size=limit('transfer_chunk_bytes')))
                        break
            return build_id, status
