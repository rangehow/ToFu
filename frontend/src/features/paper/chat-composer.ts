/**
 * Typed Turn-intent bridge from Paper Preview / LaTeX Source Editor to the
 * unified Conversation Sync v3 submission pipeline (zero DOM `#userInput`
 * mutation).
 */
import {
  submitTurnIntent,
  type SubmitTurnIntentInput,
  type SubmitTurnIntentPorts,
} from '../../conversation/application/turn-intent';

export interface ChatComposerPorts {
  convId?: () => string;
  submitIntent?: (convId: string, input: SubmitTurnIntentInput) => Promise<unknown>;
  submitPorts?: SubmitTurnIntentPorts;
  /** Legacy test injection hooks (never used in production DOM paths). */
  input?: () => HTMLTextAreaElement | null;
  send?: () => (() => unknown) | undefined;
}

/** Dispatch a paper chat / LaTeX assist request via typed `submitTurnIntent`. */
export function submitPaperChatIntent(
  input: SubmitTurnIntentInput,
  ports: ChatComposerPorts = {},
): boolean {
  const convId = ports.convId?.() ?? '';
  if (ports.submitIntent) {
    void ports.submitIntent(convId, input);
    return true;
  }
  void submitTurnIntent(convId, input, ports.submitPorts).catch(() => {
    /* surfaced by ConversationTurnStore command failure handler */
  });
  return true;
}

/** Submit a paper question or source action directly through `submitTurnIntent`
 *  without touching `#userInput`. */
export function prefillAndSendChatMessage(text: string, ports: ChatComposerPorts = {}): boolean {
  const message = text.trim();
  if (!message) return false;
  if (ports.input && ports.send) {
    const input = ports.input();
    const send = ports.send();
    if (!input || !send) return false;
    input.value = input.value.trim() ? `${input.value.replace(/\s+$/, '')}\n\n${message}` : message;
    input.dispatchEvent(new Event('input', { bubbles: true }));
    send();
    return true;
  }
  return submitPaperChatIntent(
    {
      intent: 'paper.chat.ask',
      params: { question: message },
      displayLabel: message.slice(0, 500),
    },
    ports,
  );
}
