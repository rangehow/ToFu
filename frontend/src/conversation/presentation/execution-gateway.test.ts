import { describe, expect, it } from 'vitest';
import { executionGatewayMode } from './execution-gateway';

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
});
