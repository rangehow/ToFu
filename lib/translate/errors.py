"""Typed translation failures shared by engines and delivery adapters."""

from lib.knowledge import _rust_bridge

CONTENT_GUARD_REFUSAL = 'translation refused by content guard'
CONTENT_GUARD_REFUSAL_KIND = 'content_refused'


class TranslationContentRefused(ValueError):
    def __init__(self, verdict, reason, *, attempts=0, content_fails=0):
        self.verdict, self.reason, self.attempts, self.content_fails = verdict, reason, attempts, content_fails
        super().__init__(_rust_bridge.call('translate_format_error_message', {
            'kind': 'content_refused', 'verdict': verdict, 'reason': reason, 'attempts': attempts, 'content_fails': content_fails,
        }))


class TranslationDeadlineExhausted(TimeoutError):
    retryable = True

    def __init__(self, *, deadline_seconds, dispatched_attempts, dispatch_fails=0, content_fails=0,
                 elapsed_seconds=0.0, last_err=None, chunk_label=''):
        self.deadline_seconds, self.dispatched_attempts = float(deadline_seconds), int(dispatched_attempts)
        self.dispatch_fails, self.content_fails = int(dispatch_fails), int(content_fails)
        self.elapsed_seconds, self.last_err = float(elapsed_seconds), last_err
        super().__init__(_rust_bridge.call('translate_format_error_message', {
            'kind': 'deadline_exhausted', 'deadline_seconds': self.deadline_seconds,
            'dispatched_attempts': self.dispatched_attempts, 'dispatch_fails': self.dispatch_fails,
            'content_fails': self.content_fails, 'elapsed_seconds': self.elapsed_seconds,
            'last_err': None if last_err is None else str(last_err), 'chunk_label': chunk_label,
        }))


class TranslationNoAdmissibleProvider(RuntimeError):
    retryable = True

    def __init__(self):
        super().__init__(_rust_bridge.call('translate_format_error_message', {'kind': 'no_admissible_provider'}))


__all__ = [
    'CONTENT_GUARD_REFUSAL', 'CONTENT_GUARD_REFUSAL_KIND',
    'TranslationContentRefused', 'TranslationDeadlineExhausted', 'TranslationNoAdmissibleProvider',
]
