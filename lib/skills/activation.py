"""Task-scoped skill selection, bounded disclosure, and content-free receipts (Rust-backed)."""

from __future__ import annotations

from lib.knowledge import _rust_bridge as _rb

_MAX_CONTEXT_TOKENS = 6500


class SkillSelectionError(ValueError):
    """An explicitly required guide cannot be delivered with its pinned identity."""


def verify_selected_guide(receipt: dict, bindings: list[dict]) -> None:
    _rb.call('skills_activation_verify_selected', {'receipt': receipt, 'bindings': bindings}, sanitize=True)


def instruction_receipt(skill_id: str, content: str, *, trigger: str) -> dict:
    return dict(_rb.call('skills_activation_receipt', {
        'skill_id': skill_id, 'content': content, 'trigger': trigger}))


def record_skill_use(task: dict, receipt: dict) -> None:
    task['_skillUsage'] = list(_rb.call('skills_activation_record_use', {
        'receipts': list(task.get('_skillUsage') or ()), 'receipt': dict(receipt),
    }, sanitize=True))


def bind_skill_selection(skill_ids: list[str], *, project_path: str | None = None,
                         owner_user_id: int, expected: list[dict] | None = None) -> list[dict]:
    from lib.identity import require_user_id
    from lib.skills.load import load_skill

    require_user_id(owner_user_id, context='skill selection owner')
    if not isinstance(skill_ids, list):
        raise SkillSelectionError('skill selection requires unique installed skill IDs (up to 16)')
    ids = _rb.call('skills_activation_validate_bind_ids', {'skill_ids': skill_ids}, sanitize=True)
    loaded = [{'skill_id': sid, 'content': load_skill(
        sid, project_path=project_path, owner_user_id=owner_user_id)} for sid in ids]
    return list(_rb.call('skills_activation_finalize_bindings', {
        'loaded': loaded, 'expected': expected}, sanitize=True))


def explicit_skill_context(query: str, *, task: dict | None, project_path: str | None,
                           extra_paths: list[str], owner_user_id: int | None, model: str = '',
                           required: list[dict] | None = None, review_only: bool = False) -> dict:
    from lib.skills.injection import _count_tokens
    from lib.skills.load import load_skill
    from lib.skills.registry import list_skills

    parsed = _rb.call('skills_activation_parse_query', {
        'query': query, 'owner_user_id': owner_user_id, 'project_path': project_path,
        'extra_paths': extra_paths, 'model': model, 'required': required,
        'review_only': review_only,
    }, sanitize=True)
    fingerprint = parsed['query_hash']
    previous = (task or {}).get('_selectedSkillsSnapshot')
    if isinstance(previous, dict) and previous.get('query_hash') == fingerprint:
        return previous

    result = {'query_hash': fingerprint, 'content': '', 'receipts': []}
    mentions = parsed['mentions']
    if mentions:
        skills = list_skills(project_path, extra_paths=extra_paths, owner_user_id=owner_user_id)
        by_id = {skill['id']: skill for skill in skills}
        gate = _rb.call('skills_activation_filter_mentions', {
            'prose': parsed['prose'], 'has_bindings': parsed['has_bindings'],
            'mentions': mentions, 'installed_ids': list(by_id), 'review_only': review_only,
        })
        if not gate['active']:
            if task is not None:
                task['_selectedSkillsSnapshot'] = result
            return result
        parts, binding_ids, disclosed = (
            list(gate['header_parts']), set(parsed['binding_ids']), int(parsed['disclosed_limit']))
        for skill_id in mentions[:disclosed]:
            content = (
                f'Skill not found: {skill_id}. Continue with available tools.'
                if skill_id not in by_id else load_skill(
                    skill_id, project_path=project_path, extra_paths=extra_paths,
                    owner_user_id=owner_user_id))
            receipt = instruction_receipt(
                skill_id, content, trigger='bound' if skill_id in binding_ids else 'explicit')
            verify_selected_guide(receipt, required or [])
            if _count_tokens('\n\n'.join([*parts, content, '</selected_skills>']), model) > _MAX_CONTEXT_TOKENS:
                if skill_id in binding_ids:
                    raise SkillSelectionError(
                        'Selected skill guides exceed the context budget; '
                        'choose a smaller applicable selection. No guide was truncated.')
                content = (f'Selected skill {skill_id} exceeds the remaining '
                           'context budget. Call load_skill with this exact id.')
                receipt['status'] = 'deferred'
            parts.append(content)
            result['receipts'].append(receipt)
        if len(mentions) > disclosed:
            parts.append('Additional selections require load_skill: ' + ', '.join(mentions[disclosed:]))
        parts.append('</selected_skills>')
        result['content'] = '\n\n'.join(parts)
    if task is not None:
        task['_selectedSkillsSnapshot'] = result
    return result
