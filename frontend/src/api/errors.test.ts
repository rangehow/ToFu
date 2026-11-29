/** Transient means an identical repeat can outlive the failure; every definitive rejection stays visible. */
import { describe, expect, it } from 'vitest';
import { ApiError, apiFailureMessage, isTransientApiFailure } from './errors';

const failure = (fields: Record<string, unknown>) => Object.assign(new Error('failure'), fields);

describe('isTransientApiFailure', () => {
  it.each([
    ['a transport network failure', { status: 0, code: 'network' }],
    ['a transport timeout', { status: 0, code: 'timeout' }],
    ['408', { status: 408 }],
    ['429', { status: 429 }],
    ['502', { status: 502 }],
    ['503', { status: 503 }],
    ['504', { status: 504 }],
    ['a 500 no backend request owns', { status: 500 }],
    ['a retryable storage code', { status: 409, body: { error: { storageCode: 'database_busy' } } }],
  ])('repeats %s', (_name, fields) => {
    expect(isTransientApiFailure(failure(fields))).toBe(true);
  });

  it.each([
    ['a backend-attributed 500', { status: 500, serverRequestId: 'server-rid' }],
    ['a 500 carrying a backend error body', { status: 500, body: { error: { message: 'Internal server error' } } }],
    ['a validation rejection', { status: 400 }],
    ['an authentication rejection', { status: 401 }],
    ['a busy lane', { status: 409, body: { error: { code: 'lane_busy' } } }],
    ['an aborted transport request', { status: 0, code: 'aborted' }],
    ['an unclassified error', {}],
  ])('surfaces %s', (_name, fields) => {
    expect(isTransientApiFailure(failure(fields))).toBe(false);
  });

  it('never repeats a cancellation', () => {
    expect(isTransientApiFailure(new DOMException('stopped', 'AbortError'))).toBe(false);
  });
});

describe('apiFailureMessage', () => {
  const reason = ('Storage engine 0e96a9e1f86d does not match this application '
    + '(745881327ed8). Restart to deploy the certified engine for this source.');

  it('keeps the v4 Problem detail, request id and typed code text intact', () => {
    const problem = {
      type: 'urn:tofu:problem:engine_unavailable', title: 'Bad request',
      status: 400, detail: reason, instance: '/api/v4/database/backend',
      code: 'engine_unavailable', requestId: 'rid-abcdef1234',
    };
    const error = new ApiError(`Bad request\n${reason}\nRequest ID: rid-abcdef1234`, {
      status: 400, body: problem, problem,
    });
    const message = apiFailureMessage(error);
    expect(message).toContain(reason);
    expect(message).toContain('Request ID: rid-abcdef1234');
    expect(message).not.toContain('[object Object]');
  });

  it('projects a legacy envelope object without stringifying it', () => {
    const error = { body: { error: {
      kind: 'internal', severity: 'error', retryable: false,
      message: 'Internal error', detail: reason,
      hint: 'Restart to deploy the certified engine.',
      model: '', context: '', source: 'api_v1.database.backend', raw: '',
    } } };
    const message = apiFailureMessage(error);
    expect(message).toContain(reason);
    expect(message).toContain('Restart to deploy the certified engine.');
    expect(message).not.toContain('[object Object]');
  });

  it('keeps a legacy string error', () => {
    expect(apiFailureMessage({ body: { error: 'tofu-db engine is unavailable' } }))
      .toBe('tofu-db engine is unavailable');
  });

  it('never renders a raw object or an object-stringified message', () => {
    expect(apiFailureMessage({ unexpected: true })).toBe('Unknown error');
    expect(apiFailureMessage(new Error('[object Object]'))).toBe('Unknown error');
    expect(apiFailureMessage(null)).toBe('Unknown error');
  });
});
