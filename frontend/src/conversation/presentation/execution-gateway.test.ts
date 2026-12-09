import { describe, expect, it } from 'vitest';
import { effectiveGatewayToolArgs, executionGatewayMode, isBatchExecutionGateway } from './execution-gateway';

describe('unified gateway input classification', () => {
  it.each([
    '{"other":1,"calls":[{"name":"read_files","arguments":{}}],"calls":[]}',
    '{"other":1,"calls":',
    '{"other":1,"other":2}',
  ])('retains invalid object-shaped JSON as a gateway rejection, not a running program', input => {
    expect(executionGatewayMode({toolName: 'execute', toolArgs: {input}})).toBe('batch');
  });
  it('retains an ordinary JSON literal without reserved fields as a program', () => {
    expect(executionGatewayMode({toolName: 'execute', toolArgs: {input: '{"answer":42}'}})).toBe('program');
  });
  it.each([{}, { input: '' }, { input: '   ' }])(
    'preserves empty or blank execute args as malformed batch validation (%j)',
    toolArgs => {
      expect(executionGatewayMode({ toolName: 'execute', toolArgs })).toBe('batch');
    },
  );
  it.each([
    JSON.stringify({ calls: [{ name: 'write_file', arguments: { content: 'a'.repeat(70_000) } }] }),
    JSON.stringify({ execution: 'parallel', calls: [{ name: 'write_file', arguments: { content: 'b'.repeat(70_000) } }] }),
    JSON.stringify({ input: JSON.stringify({ calls: [{ name: 'write_file', arguments: { content: 'c'.repeat(70_000) } }] }) }),
    JSON.stringify({ input: `  \n${JSON.stringify({ execution: 'parallel', calls: [{ name: 'write_file', arguments: { content: 'd'.repeat(70_000) } }] })}` }),
  ])('classifies >64 KiB JSON-stringified batch toolArgs as batch identically to object batch calls', toolArgs => {
    expect(toolArgs.length).toBeGreaterThan(65_536);
    expect(executionGatewayMode({ toolName: 'execute', toolArgs })).toBe('batch');
    expect(isBatchExecutionGateway({ toolName: 'execute', toolArgs })).toBe(true);
  });
  it.each([
    JSON.stringify({ input: `const payload = "${'x'.repeat(70_000)}"; return payload.length;` }),
    JSON.stringify({ other: 'y'.repeat(70_000), calls: [] }),
  ])('keeps >64 KiB non-leading-batch JSON-stringified toolArgs visible as unknown', toolArgs => {
    expect(toolArgs.length).toBeGreaterThan(65_536);
    expect(executionGatewayMode({ toolName: 'execute', toolArgs })).toBe('unknown');
  });
});

describe('effectiveGatewayToolArgs', () => {
  const realArgs = { input: 'return 1;' };
  const batchArgs = { calls: [{ name: 'read_files', arguments: {} }] };

  it.each([undefined, null, '', '   ', '{}', ' {} ', {}])(
    'prefers hydrated roundArgs when segmentInput is empty placeholder (%j)',
    placeholder => {
      expect(effectiveGatewayToolArgs(placeholder, realArgs)).toEqual(realArgs);
      expect(effectiveGatewayToolArgs(placeholder, batchArgs)).toEqual(batchArgs);
    },
  );

  it('keeps non-empty segmentInput ahead of roundArgs', () => {
    expect(effectiveGatewayToolArgs(realArgs, batchArgs)).toBe(realArgs);
    expect(effectiveGatewayToolArgs('{"input":"return 2;"}', realArgs)).toBe('{"input":"return 2;"}');
  });

  it('falls back to segmentInput ?? roundArgs when both sides are empty', () => {
    const emptyObj = {};
    expect(effectiveGatewayToolArgs(emptyObj, undefined)).toBe(emptyObj);
    expect(effectiveGatewayToolArgs(undefined, emptyObj)).toBe(emptyObj);
    expect(effectiveGatewayToolArgs(undefined, undefined)).toBeUndefined();
  });
});
