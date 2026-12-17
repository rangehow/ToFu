/**
 * Tool card registry: one presentation layer for tool rows. A registered
 * tool declares a localized title, a one-line summary from its arguments and
 * result, and an expanded view (`coordination.ts`); any other tool whose
 * result is a JSON object gets the generic labeled-field view. Identifiers
 * stay in the technical-details disclosure.
 *
 * Entry points: createToolCardPresentation, handleToolCardClick, mountToolResourceOfferFields.
 */
import type { ToolPresentationPorts } from './contracts';
import { PAPER_PROGRESS } from './paper';
import { COORDINATION_TOOL_PRESENTERS } from './coordination';
import {
  createToolCardPresentationCore,
  handleToolCardClick,
  mountToolResourceOfferFields,
  type ToolCardChrome,
  type ToolCardPresentation,
} from './core';

export { handleToolCardClick, mountToolResourceOfferFields };
export type { ToolCardChrome, ToolCardPresentation, ToolPresentationPorts };

export function createToolCardPresentation(ports: ToolPresentationPorts): ToolCardPresentation {
  return createToolCardPresentationCore(ports, (name) => (
    name === 'research_document' ? PAPER_PROGRESS : Object.prototype.hasOwnProperty.call(COORDINATION_TOOL_PRESENTERS, name)
      ? COORDINATION_TOOL_PRESENTERS[name] : null
  ));
}
