"""Owner-facing copy for the deterministic daily digest, in every UI language.

Responsibility: one message catalog per selectable UI language
(``frontend/src/i18n/languages.json``) for the digest's own headings and
labels, the owner's UI-language resolution, and the localized error-kind title
used for fault lines. Owner- and agent-authored values (question text, report
titles, commitment titles, project paths, conversation ids) are interpolated
verbatim; they are never translated.

Entry points: ``messages(language)``, ``resolve_ui_language(owner, *, client)``,
``error_titles(language)``.
Dependencies: standard library; ``lib.agent_core.storage_errors`` (the typed
storage failure), ``lib.http_transport.ui_languages`` (the UI language
manifest) and, lazily, ``lib.ui_language_settings``.
"""
from __future__ import annotations

import json
import os

from lib.agent_core.storage_errors import StorageError
from lib.http_transport.ui_languages import (
    DEFAULT_UI_LANGUAGE,
    UI_LANGUAGE_MANIFEST_PATH,
    UI_LANGUAGES,
)
from lib.log import get_logger

#: Durable digest-run result marker: the UI-language mirror could not be read,
#: so this run sent nothing instead of guessing a language.
LANGUAGE_UNAVAILABLE = 'language_unavailable'


class UiLanguageUnavailable(StorageError):
    """The stored UI-language mirror could not be read; it is not absent.

    The digest must not fall back to a default language and send under a
    fabricated choice. ``run_digest`` turns this into a visible skipped-run
    result carrying :data:`LANGUAGE_UNAVAILABLE`.
    """

    def __init__(self, error: StorageError):
        super().__init__(
            error.code, 'UI language storage operation failed',
            retryable=error.retryable, retry_after_ms=error.retry_after_ms,
            operation_id=error.operation_id,
            request_not_dispatched=error.request_not_dispatched,
            wire_code=error.wire_code)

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

# Portfolio labels are digest-owned copy. The underlying titles, reasons,
# values, units, IDs and project paths remain exactly as their authors wrote.
_PORTFOLIO_LABELS = {
    'zh': {
        'approval': '待你批准的机会', 'expected': '预期', 'validation': '验证成本',
        'why_owner': '需你批准的原因', 'started': '已启动项目', 'measured_by': '衡量期限',
        'why': '启动依据', 'cost_so_far': '截至目前成本', 'value': '已交付价值',
        'measured': '实测', 'promised': '承诺', 'negative': '负面结果（已结束）',
        'deferred': '已授权但未启动（实测）', 'retry': '提供方指定时间',
        'rank': '预期价值/单位成本排名', 'score': '评分', 'unmeasured': '成本未测得',
        'authorized': '授权依据', 'instruction': '你的长期指示', 'owner_approval': '你的批准（Turn）',
        'route': '可用模型线路', 'gpu': 'GPU 队列', 'estimate': '估算', 'model_cost': '模型',
        'queued': '在项目负责人当前请求后排队，尚无用量', 'usage_missing': '尚未记录用量',
        'requests': '次模型请求', 'incomplete': '至少；仍有未结算凭据',
    },
    'en': {
        'approval': 'Opportunities waiting for your approval', 'expected': 'expected', 'validation': 'validation cost',
        'why_owner': 'Why you', 'started': 'Initiatives started', 'measured_by': 'measured by',
        'why': 'Why', 'cost_so_far': 'Cost so far', 'value': 'Value delivered',
        'measured': 'measured', 'promised': 'promised', 'negative': 'Negative result (closed)',
        'deferred': 'Authorized but not started (measured)', 'retry': 'provider named',
        'rank': 'rank by expected value per unit cost', 'score': 'score', 'unmeasured': 'no measured cost',
        'authorized': 'authorized by', 'instruction': 'your standing instruction', 'owner_approval': 'your approval (Turn)',
        'route': 'model route available', 'gpu': 'GPU queue', 'estimate': 'estimated', 'model_cost': 'model',
        'queued': 'queued behind the Project Router’s current request, no usage yet', 'usage_missing': 'usage not recorded yet',
        'requests': 'model requests', 'incomplete': 'at least; a receipt is still open',
    },
    'ja': {
        'approval': '承認待ちの機会', 'expected': '期待値', 'validation': '検証コスト',
        'why_owner': '承認が必要な理由', 'started': '開始した取り組み', 'measured_by': '測定期限',
        'why': '開始理由', 'cost_so_far': 'これまでのコスト', 'value': '実現した価値',
        'measured': '実測', 'promised': '約束', 'negative': '否定的な結果（完了）',
        'deferred': '承認済み・未開始（実測）', 'retry': '提供元の指定時刻',
        'rank': '単位コスト当たり期待価値の順位', 'score': 'スコア', 'unmeasured': 'コスト未測定',
        'authorized': '承認根拠', 'instruction': 'あなたの継続指示', 'owner_approval': 'あなたの承認（Turn）',
        'route': '利用可能なモデル経路', 'gpu': 'GPU キュー', 'estimate': '見積もり', 'model_cost': 'モデル',
        'queued': 'プロジェクトリードの現在の依頼の後で待機中、使用量なし', 'usage_missing': '使用量はまだ記録されていません',
        'requests': '件のモデル要求', 'incomplete': '少なくとも；未完了の記録あり',
    },
    'ko': {
        'approval': '승인 대기 기회', 'expected': '기대값', 'validation': '검증 비용',
        'why_owner': '승인이 필요한 이유', 'started': '시작한 이니셔티브', 'measured_by': '측정 기한',
        'why': '시작 근거', 'cost_so_far': '현재까지 비용', 'value': '전달된 가치',
        'measured': '실측', 'promised': '약속', 'negative': '부정적 결과(종료)',
        'deferred': '승인됐으나 미시작(실측)', 'retry': '제공자가 지정한 시각',
        'rank': '단위 비용당 기대 가치 순위', 'score': '점수', 'unmeasured': '비용 미측정',
        'authorized': '승인 근거', 'instruction': '사용자의 상시 지시', 'owner_approval': '사용자의 승인(Turn)',
        'route': '사용 가능한 모델 경로', 'gpu': 'GPU 대기열', 'estimate': '추정', 'model_cost': '모델',
        'queued': '프로젝트 리드의 현재 요청 뒤에 대기 중, 사용량 없음', 'usage_missing': '사용량이 아직 기록되지 않음',
        'requests': '건의 모델 요청', 'incomplete': '최소; 미종결 영수증 있음',
    },
    'fr': {
        'approval': 'Opportunités en attente de votre approbation', 'expected': 'attendu', 'validation': 'coût de validation',
        'why_owner': 'Pourquoi votre approbation', 'started': 'Initiatives démarrées', 'measured_by': 'mesure prévue pour',
        'why': 'Motif', 'cost_so_far': 'Coût à ce jour', 'value': 'Valeur livrée',
        'measured': 'mesuré', 'promised': 'promis', 'negative': 'Résultat négatif (clos)',
        'deferred': 'Autorisé mais non démarré (mesuré)', 'retry': 'date indiquée par le fournisseur',
        'rank': 'rang par valeur attendue par unité de coût', 'score': 'score', 'unmeasured': 'coût non mesuré',
        'authorized': 'autorisé par', 'instruction': 'votre instruction permanente', 'owner_approval': 'votre approbation (Turn)',
        'route': 'route de modèle disponible', 'gpu': 'file GPU', 'estimate': 'estimé', 'model_cost': 'modèle',
        'queued': 'en attente derrière la demande actuelle du responsable, aucune utilisation', 'usage_missing': 'utilisation pas encore enregistrée',
        'requests': 'requêtes de modèle', 'incomplete': 'au minimum ; un reçu est encore ouvert',
    },
    'de': {
        'approval': 'Chancen, die auf Ihre Freigabe warten', 'expected': 'erwartet', 'validation': 'Validierungskosten',
        'why_owner': 'Warum Ihre Freigabe', 'started': 'Gestartete Initiativen', 'measured_by': 'Messung bis',
        'why': 'Begründung', 'cost_so_far': 'Bisherige Kosten', 'value': 'Erzielter Wert',
        'measured': 'gemessen', 'promised': 'versprochen', 'negative': 'Negatives Ergebnis (abgeschlossen)',
        'deferred': 'Freigegeben, aber nicht gestartet (gemessen)', 'retry': 'vom Anbieter genannter Zeitpunkt',
        'rank': 'Rang nach erwartetem Wert je Kosteneinheit', 'score': 'Punktzahl', 'unmeasured': 'Kosten nicht gemessen',
        'authorized': 'autorisiert durch', 'instruction': 'Ihre dauerhafte Anweisung', 'owner_approval': 'Ihre Freigabe (Turn)',
        'route': 'verfügbare Modellroute', 'gpu': 'GPU-Warteschlange', 'estimate': 'geschätzt', 'model_cost': 'Modell',
        'queued': 'hinter der aktuellen Anfrage der Projektleitung eingereiht, noch keine Nutzung', 'usage_missing': 'Nutzung noch nicht erfasst',
        'requests': 'Modellanfragen', 'incomplete': 'mindestens; ein Beleg ist noch offen',
    },
    'ru': {
        'approval': 'Возможности, ожидающие вашего одобрения', 'expected': 'ожидается', 'validation': 'стоимость проверки',
        'why_owner': 'Почему нужно ваше одобрение', 'started': 'Начатые инициативы', 'measured_by': 'срок измерения',
        'why': 'Обоснование', 'cost_so_far': 'Затраты на данный момент', 'value': 'Достигнутая ценность',
        'measured': 'измерено', 'promised': 'обещано', 'negative': 'Отрицательный результат (закрыт)',
        'deferred': 'Одобрено, но не начато (измерено)', 'retry': 'время, указанное провайдером',
        'rank': 'место по ожидаемой ценности на единицу затрат', 'score': 'оценка', 'unmeasured': 'затраты не измерены',
        'authorized': 'основание разрешения', 'instruction': 'ваше постоянное указание', 'owner_approval': 'ваше одобрение (Turn)',
        'route': 'доступный маршрут модели', 'gpu': 'очередь GPU', 'estimate': 'оценка затрат', 'model_cost': 'модель',
        'queued': 'в очереди после текущего запроса руководителя проекта, расхода пока нет', 'usage_missing': 'расход пока не записан',
        'requests': 'запросов к модели', 'incomplete': 'не менее; один чек ещё открыт',
    },
}
# These are static UI-owned labels and templates, not translations of stored
# human/provider text. Template interpolation leaves the supplied values intact.
_PORTFOLIO_DETAILS = {
    'zh': {
        'promise': '预计实现量',
        'reason_model_route_unavailable': '模型路由不可用', 'reason_provider_rate_limited': '供应商路由暂不可用',
        'reason_gpu_queue_full': 'GPU 队列资源不足', 'reason_gpu_queue_unreadable': '无法读取 GPU 队列',
        'reason_start_failed': '启动未被接受',
        'detail_model': '没有可用路由服务于 {model}（可能缺少路由、账单停止或被排除）。',
        'detail_provider': '{model} 的所有路由均被供应商暂时限制（{causes}）。',
        'detail_named': '供应商指定了重置时间。', 'detail_unnamed': '供应商未指定重置时间；下次审查再检查。',
        'detail_gpu_full': '队列 {queue} 当前可用的 {gpu_type} 少于 {count} 个。',
        'detail_gpu_unreadable': '队列 {queue} 经由 {connection} 读取失败：{error}',
        'detail_start_failed': '项目负责人未接受转发的请求（{disposition}）；若重试，请使用相同参数。',
        'cause_quota': '配额', 'cause_rate_limit': '速率限制', 'cause_upstream': '上游故障', 'cause_error': '错误',
        'disposition_busy': '暂不可接受', 'disposition_target_missing': '目标不存在', 'disposition_start_failed': '启动失败',
    },
    'en': {
        'promise': 'promised',
        'reason_model_route_unavailable': 'Model route unavailable', 'reason_provider_rate_limited': 'Provider routes held',
        'reason_gpu_queue_full': 'Insufficient GPU queue resources', 'reason_gpu_queue_unreadable': 'GPU queue unreadable',
        'reason_start_failed': 'Start not accepted',
        'detail_model': 'No admissible route serves {model} (missing route, billing stop or exclusion).',
        'detail_provider': 'Every route of {model} is held by its provider ({causes}).',
        'detail_named': 'The provider named its reset.', 'detail_unnamed': 'No provider reset was named; the next review checks again.',
        'detail_gpu_full': '{queue} has fewer than {count} available {gpu_type}(s) now.',
        'detail_gpu_unreadable': '{queue} via {connection}: {error}',
        'detail_start_failed': 'The Project Router did not accept the forwarded request ({disposition}); retry with the same arguments',
        'cause_quota': 'quota', 'cause_rate_limit': 'rate limit', 'cause_upstream': 'upstream', 'cause_error': 'error',
        'disposition_busy': 'busy', 'disposition_target_missing': 'target missing', 'disposition_start_failed': 'start failed',
    },
    'ja': {
        'promise': '実現見込み量',
        'reason_model_route_unavailable': 'モデル経路を利用できません', 'reason_provider_rate_limited': '提供元の経路が一時停止中',
        'reason_gpu_queue_full': 'GPU キューの資源不足', 'reason_gpu_queue_unreadable': 'GPU キューを読み取れません',
        'reason_start_failed': '開始が受理されませんでした',
        'detail_model': '{model} に利用可能な経路がありません（経路未設定、課金停止、除外の可能性）。',
        'detail_provider': '{model} の全経路が提供元により一時停止中です（{causes}）。',
        'detail_named': '提供元が復帰時刻を指定しました。', 'detail_unnamed': '提供元の復帰時刻は未指定です。次回の審査で再確認します。',
        'detail_gpu_full': 'キュー {queue} で現在利用できる {gpu_type} は {count} 個未満です。',
        'detail_gpu_unreadable': 'キュー {queue} を {connection} 経由で読み取れません：{error}',
        'detail_start_failed': 'プロジェクト責任者が転送要求を受理しませんでした（{disposition}）。再試行時は同じ引数を使用してください。',
        'cause_quota': '割当量', 'cause_rate_limit': '速度制限', 'cause_upstream': '上流の障害', 'cause_error': 'エラー',
        'disposition_busy': '現在受理できません', 'disposition_target_missing': '対象なし', 'disposition_start_failed': '開始失敗',
    },
    'ko': {
        'promise': '예상 실현량',
        'reason_model_route_unavailable': '모델 경로를 사용할 수 없음', 'reason_provider_rate_limited': '제공자 경로가 일시 중단됨',
        'reason_gpu_queue_full': 'GPU 대기열 자원 부족', 'reason_gpu_queue_unreadable': 'GPU 대기열을 읽을 수 없음',
        'reason_start_failed': '시작 요청이 수락되지 않음',
        'detail_model': '{model}에 사용할 수 있는 경로가 없습니다(경로 누락, 결제 중단 또는 제외 가능).',
        'detail_provider': '{model}의 모든 경로가 제공자에 의해 일시 중단되었습니다({causes}).',
        'detail_named': '제공자가 재설정 시각을 지정했습니다.', 'detail_unnamed': '제공자가 재설정 시각을 지정하지 않았으며 다음 검토에서 다시 확인합니다.',
        'detail_gpu_full': '대기열 {queue}에서 현재 사용 가능한 {gpu_type}가 {count}개 미만입니다.',
        'detail_gpu_unreadable': '대기열 {queue}를 {connection} 경유로 읽지 못했습니다: {error}',
        'detail_start_failed': '프로젝트 리드가 전달된 요청을 수락하지 않았습니다({disposition}). 재시도할 때는 같은 인수를 사용하세요.',
        'cause_quota': '할당량', 'cause_rate_limit': '속도 제한', 'cause_upstream': '상위 서비스 장애', 'cause_error': '오류',
        'disposition_busy': '현재 수락 불가', 'disposition_target_missing': '대상 없음', 'disposition_start_failed': '시작 실패',
    },
    'fr': {
        'promise': 'quantité prévue',
        'reason_model_route_unavailable': 'Route de modèle indisponible', 'reason_provider_rate_limited': 'Routes du fournisseur suspendues',
        'reason_gpu_queue_full': 'Ressources GPU insuffisantes', 'reason_gpu_queue_unreadable': 'File GPU illisible',
        'reason_start_failed': 'Démarrage non accepté',
        'detail_model': 'Aucune route admissible ne dessert {model} (route absente, arrêt de facturation ou exclusion possibles).',
        'detail_provider': 'Toutes les routes de {model} sont suspendues par leur fournisseur ({causes}).',
        'detail_named': 'Le fournisseur a indiqué sa date de réinitialisation.', 'detail_unnamed': 'Aucune date de réinitialisation indiquée ; la prochaine revue vérifiera à nouveau.',
        'detail_gpu_full': 'La file {queue} dispose actuellement de moins de {count} {gpu_type}.',
        'detail_gpu_unreadable': 'Lecture de la file {queue} via {connection} impossible : {error}',
        'detail_start_failed': 'Le responsable du projet n’a pas accepté la demande transférée ({disposition}) ; en cas de nouvel essai, utilisez les mêmes arguments.',
        'cause_quota': 'quota', 'cause_rate_limit': 'limite de débit', 'cause_upstream': 'incident en amont', 'cause_error': 'erreur',
        'disposition_busy': 'indisponible', 'disposition_target_missing': 'cible absente', 'disposition_start_failed': 'échec du démarrage',
    },
    'de': {
        'promise': 'vorgesehene Menge',
        'reason_model_route_unavailable': 'Modellroute nicht verfügbar', 'reason_provider_rate_limited': 'Anbieterrouten angehalten',
        'reason_gpu_queue_full': 'Zu wenige GPU-Ressourcen', 'reason_gpu_queue_unreadable': 'GPU-Warteschlange nicht lesbar',
        'reason_start_failed': 'Start nicht angenommen',
        'detail_model': 'Keine zulässige Route bedient {model} (möglicherweise fehlende Route, Abrechnungsstopp oder Ausschluss).',
        'detail_provider': 'Alle Routen für {model} sind vom Anbieter angehalten ({causes}).',
        'detail_named': 'Der Anbieter hat einen Rücksetzzeitpunkt genannt.', 'detail_unnamed': 'Kein Rücksetzzeitpunkt genannt; die nächste Prüfung kontrolliert erneut.',
        'detail_gpu_full': 'In Warteschlange {queue} sind derzeit weniger als {count} {gpu_type} verfügbar.',
        'detail_gpu_unreadable': 'Warteschlange {queue} über {connection} nicht lesbar: {error}',
        'detail_start_failed': 'Die Projektleitung hat die weitergeleitete Anfrage nicht angenommen ({disposition}); bei erneutem Versuch dieselben Argumente verwenden.',
        'cause_quota': 'Kontingent', 'cause_rate_limit': 'Ratenbegrenzung', 'cause_upstream': 'vorgelagerte Störung', 'cause_error': 'Fehler',
        'disposition_busy': 'derzeit nicht annehmbar', 'disposition_target_missing': 'Ziel fehlt', 'disposition_start_failed': 'Start fehlgeschlagen',
    },
    'ru': {
        'promise': 'планируемый объём',
        'reason_model_route_unavailable': 'Маршрут модели недоступен', 'reason_provider_rate_limited': 'Маршруты провайдера приостановлены',
        'reason_gpu_queue_full': 'Недостаточно ресурсов GPU', 'reason_gpu_queue_unreadable': 'Не удалось прочитать очередь GPU',
        'reason_start_failed': 'Запуск не принят',
        'detail_model': 'Нет доступного маршрута для {model} (возможно, маршрут отсутствует, оплата остановлена или действует исключение).',
        'detail_provider': 'Все маршруты {model} приостановлены провайдером ({causes}).',
        'detail_named': 'Провайдер указал время сброса.', 'detail_unnamed': 'Время сброса не указано; следующая проверка повторит измерение.',
        'detail_gpu_full': 'В очереди {queue} сейчас доступно менее {count} {gpu_type}.',
        'detail_gpu_unreadable': 'Не удалось прочитать очередь {queue} через {connection}: {error}',
        'detail_start_failed': 'Руководитель проекта не принял пересланный запрос ({disposition}); при повторной попытке используйте те же аргументы.',
        'cause_quota': 'квота', 'cause_rate_limit': 'ограничение частоты', 'cause_upstream': 'ошибка вышестоящего сервиса', 'cause_error': 'ошибка',
        'disposition_busy': 'сейчас не может принять', 'disposition_target_missing': 'цель отсутствует', 'disposition_start_failed': 'ошибка запуска',
    },
}
if set(_PORTFOLIO_DETAILS) != set(_PORTFOLIO_LABELS):
    raise RuntimeError('portfolio detail catalogs must cover the UI languages')
for _code, _details in _PORTFOLIO_DETAILS.items():
    _PORTFOLIO_LABELS[_code].update(_details)

_PORTFOLIO_REFERENCE_KEYS = frozenset(_PORTFOLIO_LABELS[DEFAULT_UI_LANGUAGE])
if set(_PORTFOLIO_LABELS) != set(UI_LANGUAGES) or any(
        frozenset(labels) != _PORTFOLIO_REFERENCE_KEYS for labels in _PORTFOLIO_LABELS.values()):
    raise RuntimeError('portfolio digest labels must cover every UI language with the same keys')
for _code, _labels in _PORTFOLIO_LABELS.items():
    _MESSAGES[_code].update({f'portfolio_{key}': value for key, value in _labels.items()})

_REFERENCE_KEYS = frozenset(_MESSAGES[DEFAULT_UI_LANGUAGE])
if set(_MESSAGES) != set(UI_LANGUAGES) or any(
        frozenset(catalog) != _REFERENCE_KEYS for catalog in _MESSAGES.values()):
    raise RuntimeError(
        'digest message catalogs must cover exactly the UI languages with '
        'the same keys')


def normalize_language(language: str | None) -> str:
    """Normalize explicit and stored choices to the manifest-supported code."""
    code = str(language or '').lower()
    return code if code in UI_LANGUAGES else DEFAULT_UI_LANGUAGE


def messages(language: str | None) -> dict[str, str]:
    """The digest copy for ``language``; an unknown code gets the manifest default."""
    return _MESSAGES[normalize_language(language)]


def error_titles(language: str | None) -> dict[str, str]:
    """The shipped UI catalog's ``err.k.<kind>.title`` entries for ``language``.

    Those titles are the interface's own vocabulary for a fault kind (already
    present in all seven catalogs), so the digest never prints the internal
    ``kind`` enum to the owner.
    """
    code = normalize_language(language)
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
    """Read the owner's confirmed UI-language mirror at assembly start.

    A missing mirror uses the manifest default. A storage failure is not a
    missing setting: raise :class:`UiLanguageUnavailable` so the digest run
    sends nothing instead of a wrongly localized message.
    """
    from lib.ui_language_settings import read_ui_language

    try:
        return read_ui_language(owner, client=client)['language'] or DEFAULT_UI_LANGUAGE
    except StorageError as error:
        raise UiLanguageUnavailable(error) from None


__all__ = ['LANGUAGE_UNAVAILABLE', 'UiLanguageUnavailable', 'error_titles', 'messages',
           'normalize_language', 'resolve_ui_language']
