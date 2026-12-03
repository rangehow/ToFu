"""One board read's private witnesses for selected dispatch evidence."""
from copy import deepcopy

from lib.conversations import _rust_bridge as _rb

_MISSING = object()


def _k(identity) -> str:
    return f'{identity[0]}\0{identity[1]}'


class EvidenceWitness:
    def __init__(self, *, sources=()):
        self.sources, self.store = sources, None
        self.documents, self.versions, self.checks, self.valid = {}, {}, [], True

    def _store(self, repository):
        from lib.project_dispatch.segmented import SegmentedDispatch
        store = SegmentedDispatch(repository)
        if self.store is not None and self.store.scope != store.scope:
            self.valid = False
            return None
        if self.store is None:
            self.store = store
        return store

    def has_assignment(self, identity):
        key = ('assignments', identity)
        return key in self.documents or any(key in s.documents for s in self.sources)

    def observe(self, repository, documents):
        if self._store(repository) is None:
            return
        ok = _rb.invoke('mailbox_progress_ops', 'check_witness_observe',
            existing_docs={_k(k): v for k, v in self.documents.items()},
            existing_versions={_k(k): v for k, v in self.versions.items()},
            incoming=[{'key': _k(i), 'kind': i[0], 'doc': d} for i, d in documents.items()])
        if not ok:
            self.valid = False
        self.documents.update(documents)

    def before_assignment_read(self, repository, identity):
        store = self._store(repository)
        if store is None:
            return None
        key = ('assignments', identity)
        if key not in self.documents:
            for src in self.sources:
                if key in src.documents:
                    if src.store is None or src.store.scope != store.scope:
                        self.valid = False
                        return None
                    self.observe(repository, {key: src.documents[key]})
                    break
        if key in self.documents:
            doc = self.documents[key]
            return doc.get('version') if isinstance(doc, dict) else None
        if key in self.versions:
            return self.versions[key]
        try:
            version = repository.assignment_version(identity)
        except Exception:
            return None
        return version if type(version) is int and version >= 1 else None

    def assignment_snapshot(self, identity, version):
        doc = self.documents.get(('assignments', identity))
        if doc is None:
            return None
        rec = (doc.get('value') or {}).get('record') if isinstance(doc, dict) else None
        if not isinstance(rec, dict) or rec.get('id') != identity or doc.get('version') != version:
            self.valid = False
            return None
        return deepcopy(rec)

    def assignment_read(self, identity, row, version):
        key = ('assignments', identity)
        doc = self.documents.get(key, _MISSING)
        if doc is not _MISSING:
            rec = ((doc or {}).get('value') or {}).get('record')
            if rec != row or doc.get('version') != version:
                self.valid = False
        else:
            old = self.versions.get(key)
            if old is not None and old != version:
                self.valid = False
            self.versions[key] = version

    def covers(self, work_evidence):
        groups = [work_evidence] + list(work_evidence.get('additionalRequests') or [])
        return all(('assignments', r.get('assignmentId')) in self.documents
                   for g in groups for r in g.get('rows') or ())

    def verify(self):
        return verify_witnesses(self)[0]


def verify_witnesses(*witnesses):
    valid, identities, store = [w.valid for w in witnesses], set(), None
    for i, w in enumerate(witnesses):
        try:
            if valid[i] and not all(check() for check in w.checks):
                valid[i] = False
        except Exception:
            valid[i] = False
        needed = set(w.documents) | set(w.versions)
        if not needed:
            continue
        if w.store is None or (store is not None and store.scope != w.store.scope):
            valid[i] = False
            continue
        store = w.store
        identities.update(needed)
    if not identities:
        return valid
    try:
        current = store.get_many(identities)
    except Exception:
        return [False if w.documents or w.versions else s for w, s in zip(witnesses, valid)]
    return _rb.invoke('mailbox_progress_ops', 'check_witness_verify',
        current={_k(k): v for k, v in current.items()},
        witnesses=[{'valid': valid[i], 'documents': {_k(k): v for k, v in w.documents.items()},
                    'versions': {_k(k): v for k, v in w.versions.items()}} for i, w in enumerate(witnesses)])
