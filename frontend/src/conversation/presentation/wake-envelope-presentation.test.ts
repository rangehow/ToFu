import { describe, expect, it } from 'vitest';
import { parseWakeEnvelopePresentation } from './wake-envelope-presentation';

const localize = (_key: string, fallback: string): string => fallback;

describe('parseWakeEnvelopePresentation', () => {
  it('keeps courier code only in the technical payload', () => {
    const raw = 'Run this exact code inside execute and return compact JSON:\nawait tools.invoke("paper_audit", {})';
    const parsed = parseWakeEnvelopePresentation(raw, null, localize);
    expect(parsed.isStructuredEnvelope).toBe(true);
    expect(parsed.executivePreview).toBe('System task brief');
    expect(parsed.summaryMarkdown).toBe('');
    expect(parsed.rawPayload).toBe(raw);
  });
  it('extracts plain-language summary and folds technical metadata for Worker Settlement Notices', () => {
    const raw = [
      '[Worker Settlement Notice · assignment_id=asgn-42 · worker=conv-worker-7 · status=completed]',
      'Title: Fix desktop download quarantine card',
      'Workspace: /mnt/work/ToFu',
      'Branch: feat/win-quarantine',
      'HEAD commit: 9f8e7d6c5b4a3210',
      'Diff stat:',
      ' client-downloads.ts | 42 ++--',
      '',
      'Worker final output:',
      'Upgraded the quarantine notice to a structured card with a direct Releases CTA.',
    ].join('\n');

    const parsed = parseWakeEnvelopePresentation(raw, null, localize);
    expect(parsed.isStructuredEnvelope).toBe(true);
    expect(parsed.executivePreview).toBe('Fix desktop download quarantine card');
    expect(parsed.executivePreview).not.toContain('asgn-42');
    expect(parsed.executivePreview).not.toContain('9f8e7d6c');
    expect(parsed.highlights).toEqual(expect.arrayContaining([
      expect.objectContaining({ label: 'Status', value: 'Completed', tone: 'success' }),
      expect.objectContaining({ label: 'Task', value: 'Fix desktop download quarantine card' }),
    ]));
    expect(parsed.summaryMarkdown).toContain('Upgraded the quarantine notice');
    expect(parsed.summaryMarkdown).not.toContain('assignment_id=asgn-42');
    expect(parsed.summaryMarkdown).not.toContain('9f8e7d6c5b4a3210');
    expect(parsed.technicalMetadata).toEqual(expect.arrayContaining([
      expect.objectContaining({ key: 'assignment_id', value: 'asgn-42' }),
      expect.objectContaining({ key: 'worker', value: 'conv-worker-7' }),
      expect.objectContaining({ key: 'HEAD commit', value: '9f8e7d6c5b4a3210' }),
      expect.objectContaining({ key: 'Branch', value: 'feat/win-quarantine' }),
    ]));
    expect(parsed.rawPayload).toBe(raw);
  });

  it('folds raw XML envelopes and sanitizes XML tags from collapsed previews', () => {
    const raw = [
      '<worker_settlement assignment_id="asgn-99" status="failed">',
      '  <title>Build release artifacts</title>',
      '  <error>Signing key unavailable</error>',
      '  <summary>Stopped before uploading unsigned binaries.</summary>',
      '  <commit_sha>deadbeef12345678</commit_sha>',
      '</worker_settlement>',
    ].join('\n');

    const parsed = parseWakeEnvelopePresentation(raw, {
      kind: 'worker_settlement',
      tone: 'danger',
      labelKey: 'conversation.wake.workerFailed',
      labelFallback: 'Task failed',
      summary: '<worker_settlement assignment_id="asgn-99">Build release artifacts</worker_settlement>',
    }, localize);

    expect(parsed.isStructuredEnvelope).toBe(true);
    expect(parsed.executivePreview).toBe('Build release artifacts');
    expect(parsed.executivePreview).not.toContain('<worker_settlement');
    expect(parsed.executivePreview).not.toContain('asgn-99');
    expect(parsed.highlights).toEqual(expect.arrayContaining([
      expect.objectContaining({ label: 'Task', value: 'Build release artifacts' }),
      expect.objectContaining({ label: 'Issue', value: 'Signing key unavailable', tone: 'danger' }),
    ]));
    expect(parsed.summaryMarkdown).toBe('Stopped before uploading unsigned binaries.');
    expect(parsed.technicalMetadata).toEqual(expect.arrayContaining([
      expect.objectContaining({ key: 'assignment_id', value: 'asgn-99' }),
      expect.objectContaining({ key: 'commit_sha', value: 'deadbeef12345678' }),
    ]));
  });

  it('folds raw JSON envelopes and watch-event internal tool directives', () => {
    const watchRaw = [
      '[Conversation Watch Event: waiting_for_user]',
      'Summary: Worker asked whether to overwrite existing config',
      'Details: {"watch_id":"w-77","conv_id":"c-9"}',
      'Next step: call `conversations_snapshot` / `conversation_tail` to inspect or `conversation_intervene` to act.',
    ].join('\n');

    const watch = parseWakeEnvelopePresentation(watchRaw, null, localize);
    expect(watch.isStructuredEnvelope).toBe(true);
    expect(watch.executivePreview).toBe('Worker asked whether to overwrite existing config');
    expect(watch.summaryMarkdown).not.toContain('watch_id');
    expect(watch.summaryMarkdown).not.toContain('conversations_snapshot');
    expect(watch.technicalMetadata).toEqual(expect.arrayContaining([
      expect.objectContaining({ key: 'Details', value: '{"watch_id":"w-77","conv_id":"c-9"}' }),
      expect.objectContaining({ key: 'raw_directive' }),
    ]));

    const jsonRaw = JSON.stringify({
      title: 'Nightly index audit',
      status: 'completed',
      summary: 'All shards healthy with zero orphan rows.',
      assignment_id: 'asgn-json-1',
    });
    const jsonParsed = parseWakeEnvelopePresentation(jsonRaw, null, localize);
    expect(jsonParsed.isStructuredEnvelope).toBe(true);
    expect(jsonParsed.executivePreview).toBe('Nightly index audit');
    expect(jsonParsed.summaryMarkdown).toBe('All shards healthy with zero orphan rows.');
    expect(jsonParsed.technicalMetadata).toEqual(expect.arrayContaining([
      expect.objectContaining({ key: 'assignment_id', value: 'asgn-json-1' }),
    ]));
  });

  it('keeps ordinary plain-prose briefs non-structured', () => {
    const prose = '\n## Continue the request.\n\nYour task board and Worker states follow.';
    const parsed = parseWakeEnvelopePresentation(prose, null, localize);
    expect(parsed.isStructuredEnvelope).toBe(false);
    expect(parsed.executivePreview).toBe('Continue the request.');
    expect(parsed.summaryMarkdown).toBe(prose);
  });
});
