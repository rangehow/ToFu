import { asRecord } from '../../core/value-guards';

export type ContractRecord = Record<string, unknown>;
export type ContractSource = unknown | (() => unknown);

export const record: (value: unknown) => ContractRecord | null = asRecord;

export function resolveDirectContractSource(
  source?: ContractSource,
): ContractRecord | null {
  let contract = source;
  if (typeof source === 'function') {
    try {
      contract = source();
    } catch {
      contract = null;
    }
  }
  return record(contract);
}

export function resolveContractSource(
  name: string,
  source?: ContractSource,
): ContractRecord | null {
  const wrapper = resolveDirectContractSource(source);
  if (!wrapper) return null;
  return Object.prototype.hasOwnProperty.call(wrapper, name)
    ? record(wrapper[name]) : wrapper;
}
