"""Owner-facing copy for the deterministic daily digest, in every UI language.

Responsibility: one message catalog per selectable UI language
(``frontend/src/i18n/languages.json``) for the digest's own headings and
labels, the owner's UI-language resolution, and the localized error-kind title
used for fault lines. Owner- and agent-authored values (question text, report
titles, commitment titles, project paths, conversation ids) are interpolated
verbatim; they are never translated.

Entry points: ``messages(language)``, ``resolve_ui_language(owner, *, client)``,
``error_titles(language)``.
Dependencies: standard library; ``lib.http_transport.ui_languages`` (the UI
language manifest) and, lazily, ``lib.conversations.repository``.
"""
from __future__ import annotations

import json
import os

from lib.http_transport.ui_languages import (
    DEFAULT_UI_LANGUAGE,
    UI_LANGUAGE_MANIFEST_PATH,
    UI_LANGUAGES,
)
from lib.log import get_logger

logger = get_logger(__name__)

_LOCALES_DIR = os.path.join(
    os.path.dirname(UI_LANGUAGE_MANIFEST_PATH), 'locales')

# Counts are phrased count-neutrally (a label plus a number) so one template is
# correct in every language instead of an English plural suffix.
_MESSAGES: dict[str, dict[str, str]] = {
    'zh': {
        'title': '每日摘要',
        'window_since': '时间窗口：{since} → {now}',
        'window_day': '日期：{date}',
        'questions_title': '待你决定：{count}',
        'question_line': '  {marker}{question}（{age}）',
        'question_source': '  来自 {conversation}',
        'question_default': '  默认：{default}',
        'age_hours': '{count} 小时',
        'age_days': '{count} 天',
        'overdue_title': '逾期承诺：{count}',
        'commitment_line': '  “{title}”{project} · 应于 {due} 完成{slips}',
        'project_suffix': '（{project}）',
        'commitment_slips': ' · 已延期 {count} 次',
        'faults_title': '故障：{count}',
        'fault_group': '  {title} · {count} 次',
        'fault_subjects': '  {subjects} · 首次 {first}',
        'fault_conversation': '{conversation}（{role}）×{count}',
        'fault_projects': '  项目：{projects}',
        'deliveries_title': '已确认交付：{count}',
        'delivery_line': '  {title}{project}',
        'silent_title': '有活动但未汇报：{projects}',
        'unknown_fault': '未分类故障（{kind}）',
        'unknown_subject': '未识别任务',
        'role_global_router': '总负责人',
        'role_project_router': '项目负责人',
        'role_worker': 'Worker',
        'role_watchdog': 'Watchdog',
        'role_task': '任务',
        'list_separator': '、',
    },
    'en': {
        'title': 'Daily digest',
        'window_since': 'Window: {since} → {now}',
        'window_day': 'Date: {date}',
        'questions_title': 'Decisions waiting: {count}',
        'question_line': '  {marker}{question} ({age})',
        'question_source': '  from {conversation}',
        'question_default': '  Default: {default}',
        'age_hours': '{count}h',
        'age_days': '{count}d',
        'overdue_title': 'Overdue commitments: {count}',
        'commitment_line': '  "{title}"{project} · due {due}{slips}',
        'project_suffix': ' ({project})',
        'commitment_slips': ' · moved {count}×',
        'faults_title': 'Open faults: {count}',
        'fault_group': '  {title} · {count}×',
        'fault_subjects': '  {subjects} · first seen {first}',
        'fault_conversation': '{conversation} ({role}) ×{count}',
        'fault_projects': '  projects: {projects}',
        'deliveries_title': 'Verified deliveries: {count}',
        'delivery_line': '  {title}{project}',
        'silent_title': 'Active but silent: {projects}',
        'unknown_fault': 'Unclassified fault ({kind})',
        'unknown_subject': 'unidentified task',
        'role_global_router': 'Global Router',
        'role_project_router': 'Project lead',
        'role_worker': 'Worker',
        'role_watchdog': 'Watchdog',
        'role_task': 'Task',
        'list_separator': ', ',
    },
    'ja': {
        'title': 'デイリーダイジェスト',
        'window_since': '対象期間：{since} → {now}',
        'window_day': '日付：{date}',
        'questions_title': '判断待ち：{count}',
        'question_line': '  {marker}{question}（{age}）',
        'question_source': '  送信元 {conversation}',
        'question_default': '  既定：{default}',
        'age_hours': '{count} 時間',
        'age_days': '{count} 日',
        'overdue_title': '期限超過の約束：{count}',
        'commitment_line': '  「{title}」{project} · 期限 {due}{slips}',
        'project_suffix': '（{project}）',
        'commitment_slips': ' · {count} 回延期',
        'faults_title': '障害：{count}',
        'fault_group': '  {title} · {count} 件',
        'fault_subjects': '  {subjects} · 初回 {first}',
        'fault_conversation': '{conversation}（{role}）×{count}',
        'fault_projects': '  プロジェクト：{projects}',
        'deliveries_title': '確認済みの納品：{count}',
        'delivery_line': '  {title}{project}',
        'silent_title': '稼働中だが報告なし：{projects}',
        'unknown_fault': '未分類の障害（{kind}）',
        'unknown_subject': '不明なタスク',
        'role_global_router': '総括リード',
        'role_project_router': 'プロジェクトリード',
        'role_worker': 'ワーカー',
        'role_watchdog': 'ウォッチドッグ',
        'role_task': 'タスク',
        'list_separator': '、',
    },
    'ko': {
        'title': '데일리 다이제스트',
        'window_since': '기간: {since} → {now}',
        'window_day': '날짜: {date}',
        'questions_title': '결정 대기: {count}',
        'question_line': '  {marker}{question} ({age})',
        'question_source': '  출처 {conversation}',
        'question_default': '  기본값: {default}',
        'age_hours': '{count}시간',
        'age_days': '{count}일',
        'overdue_title': '기한 지난 약속: {count}',
        'commitment_line': '  "{title}"{project} · 기한 {due}{slips}',
        'project_suffix': ' ({project})',
        'commitment_slips': ' · {count}회 연기',
        'faults_title': '장애: {count}',
        'fault_group': '  {title} · {count}건',
        'fault_subjects': '  {subjects} · 최초 {first}',
        'fault_conversation': '{conversation} ({role}) ×{count}',
        'fault_projects': '  프로젝트: {projects}',
        'deliveries_title': '확인된 전달: {count}',
        'delivery_line': '  {title}{project}',
        'silent_title': '활동 중이나 보고 없음: {projects}',
        'unknown_fault': '분류되지 않은 장애 ({kind})',
        'unknown_subject': '알 수 없는 작업',
        'role_global_router': '총괄 리드',
        'role_project_router': '프로젝트 리드',
        'role_worker': '워커',
        'role_watchdog': '워치독',
        'role_task': '작업',
        'list_separator': ', ',
    },
    'fr': {
        'title': 'Résumé quotidien',
        'window_since': 'Période : {since} → {now}',
        'window_day': 'Date : {date}',
        'questions_title': 'Décisions en attente : {count}',
        'question_line': '  {marker}{question} ({age})',
        'question_source': '  de {conversation}',
        'question_default': '  Par défaut : {default}',
        'age_hours': '{count} h',
        'age_days': '{count} j',
        'overdue_title': 'Engagements en retard : {count}',
        'commitment_line': '  « {title} »{project} · échéance {due}{slips}',
        'project_suffix': ' ({project})',
        'commitment_slips': ' · reporté {count} fois',
        'faults_title': 'Incidents : {count}',
        'fault_group': '  {title} · {count}×',
        'fault_subjects': '  {subjects} · premier {first}',
        'fault_conversation': '{conversation} ({role}) ×{count}',
        'fault_projects': '  projets : {projects}',
        'deliveries_title': 'Livraisons confirmées : {count}',
        'delivery_line': '  {title}{project}',
        'silent_title': 'Actifs mais silencieux : {projects}',
        'unknown_fault': 'Incident non classé ({kind})',
        'unknown_subject': 'tâche non identifiée',
        'role_global_router': 'Coordinateur global',
        'role_project_router': 'Responsable de projet',
        'role_worker': 'Worker',
        'role_watchdog': 'Watchdog',
        'role_task': 'Tâche',
        'list_separator': ', ',
    },
    'de': {
        'title': 'Tagesübersicht',
        'window_since': 'Zeitraum: {since} → {now}',
        'window_day': 'Datum: {date}',
        'questions_title': 'Offene Entscheidungen: {count}',
        'question_line': '  {marker}{question} ({age})',
        'question_source': '  von {conversation}',
        'question_default': '  Standard: {default}',
        'age_hours': '{count} Std.',
        'age_days': '{count} T.',
        'overdue_title': 'Überfällige Zusagen: {count}',
        'commitment_line': '  „{title}“{project} · fällig {due}{slips}',
        'project_suffix': ' ({project})',
        'commitment_slips': ' · {count}× verschoben',
        'faults_title': 'Störungen: {count}',
        'fault_group': '  {title} · {count}×',
        'fault_subjects': '  {subjects} · zuerst {first}',
        'fault_conversation': '{conversation} ({role}) ×{count}',
        'fault_projects': '  Projekte: {projects}',
        'deliveries_title': 'Bestätigte Lieferungen: {count}',
        'delivery_line': '  {title}{project}',
        'silent_title': 'Aktiv, aber ohne Meldung: {projects}',
        'unknown_fault': 'Nicht klassifizierte Störung ({kind})',
        'unknown_subject': 'unbekannte Aufgabe',
        'role_global_router': 'Global Router',
        'role_project_router': 'Projektleitung',
        'role_worker': 'Worker',
        'role_watchdog': 'Watchdog',
        'role_task': 'Aufgabe',
        'list_separator': ', ',
    },
    'ru': {
        'title': 'Ежедневная сводка',
        'window_since': 'Период: {since} → {now}',
        'window_day': 'Дата: {date}',
        'questions_title': 'Ожидают решения: {count}',
        'question_line': '  {marker}{question} ({age})',
        'question_source': '  от {conversation}',
        'question_default': '  По умолчанию: {default}',
        'age_hours': '{count} ч',
        'age_days': '{count} д',
        'overdue_title': 'Просроченные обещания: {count}',
        'commitment_line': '  «{title}»{project} · срок {due}{slips}',
        'project_suffix': ' ({project})',
        'commitment_slips': ' · перенесено {count} раз',
        'faults_title': 'Сбои: {count}',
        'fault_group': '  {title} · {count}×',
        'fault_subjects': '  {subjects} · впервые {first}',
        'fault_conversation': '{conversation} ({role}) ×{count}',
        'fault_projects': '  Проекты: {projects}',
        'deliveries_title': 'Подтверждённые поставки: {count}',
        'delivery_line': '  {title}{project}',
        'silent_title': 'Активны, но молчат: {projects}',
        'unknown_fault': 'Неклассифицированный сбой ({kind})',
        'unknown_subject': 'неизвестная задача',
        'role_global_router': 'Глобальный координатор',
        'role_project_router': 'Руководитель проекта',
        'role_worker': 'Исполнитель',
        'role_watchdog': 'Сторож',
        'role_task': 'Задача',
        'list_separator': ', ',
    },
}

_REFERENCE_KEYS = frozenset(_MESSAGES[DEFAULT_UI_LANGUAGE])
if set(_MESSAGES) != set(UI_LANGUAGES) or any(
        frozenset(catalog) != _REFERENCE_KEYS for catalog in _MESSAGES.values()):
    raise RuntimeError(
        'digest message catalogs must cover exactly the UI languages with '
        'the same keys')


def messages(language: str | None) -> dict[str, str]:
    """The digest copy for ``language``; an unknown code gets the manifest default."""
    return _MESSAGES.get(str(language or '').lower(), _MESSAGES[DEFAULT_UI_LANGUAGE])


def error_titles(language: str | None) -> dict[str, str]:
    """The shipped UI catalog's ``err.k.<kind>.title`` entries for ``language``.

    Those titles are the interface's own vocabulary for a fault kind (already
    present in all seven catalogs), so the digest never prints the internal
    ``kind`` enum to the owner.
    """
    code = str(language or '').lower()
    if code not in UI_LANGUAGES:
        code = DEFAULT_UI_LANGUAGE
    try:
        with open(os.path.join(_LOCALES_DIR, f'{code}.json'), encoding='utf-8') as handle:
            catalog = json.load(handle)
    except (OSError, ValueError) as error:
        logger.warning('[Digest] UI catalog %s unavailable: %s', code, error)
        return {}
    if not isinstance(catalog, dict):
        return {}
    return {key: value for key, value in catalog.items()
            if key.startswith('err.k.') and key.endswith('.title') and isinstance(value, str)}


def resolve_ui_language(owner: int, *, client=None) -> str:
    """The owner's UI language as recorded by the interface on its latest turn.

    The UI writes ``uiLang`` into conversation settings with every turn
    (``lib.conv_config``); the most recently updated conversation therefore
    carries the language the owner is using. With no such record the manifest
    default applies, the same default the request cookie and translate target
    use.
    """
    try:
        from lib.conversations.repository import ConversationRepository
        repository = (
            ConversationRepository(client_factory=lambda **_: client)
            if client is not None else ConversationRepository())
        for snapshot in repository.list(
                user_id=owner, order_by='updated_at_desc',
                include_messages=False, settings_keys=('uiLang',)):
            settings = snapshot.metadata.get('settings') or {}
            code = str(settings.get('uiLang') or '').strip().lower()
            if code in UI_LANGUAGES:
                return code
    except Exception as error:
        logger.warning('[Digest] UI language unavailable; using the default: %s', error)
    return DEFAULT_UI_LANGUAGE


__all__ = ['error_titles', 'messages', 'resolve_ui_language']
