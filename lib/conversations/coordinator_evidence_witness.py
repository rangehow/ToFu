"""One board read's private witnesses for selected dispatch evidence.

Dispatch documents cannot be deleted, so their version advances even when an
update restores the previous value. Witnesses are request-local and never grant
permission; the ordinary owner/tenant/binding checks still apply to each row.
"""


class EvidenceWitness:
    def __init__(self, *, sources=()):
        self.sources = sources
        self.store = None
        self.documents = {}
        self.versions = {}
        self.checks = []
        self.valid = True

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
        """Whether this request already holds the assignment document, without a storage read."""
        key = ('assignments', identity)
        return key in self.documents or any(key in source.documents for source in self.sources)

    def observe(self, repository, documents):
        if self._store(repository) is None:
            return
        for identity, document in documents.items():
            # Only settlements can be witnessed absent; this collection cannot
            # delete evidence and an absent assignment cannot authorize a row.
            if document is None:
                if identity[0] != 'coordinatorSettlements':
                    self.valid = False
            elif not isinstance(document, dict) or type(document.get('version')) is not int or document['version'] < 1:
                self.valid = False
            old = self.documents.get(identity, _MISSING)
            if old is not _MISSING and old != document:
                self.valid = False
            prior = self.versions.get(identity)
            if prior is not None and (not isinstance(document, dict) or document.get('version') != prior):
                self.valid = False
            self.documents[identity] = document

    def before_assignment_read(self, repository, identity):
        """Pin before a point read when no earlier document supplied its version."""
        store = self._store(repository)
        if store is None:
            return None
        key = ('assignments', identity)
        if key not in self.documents:
            for source in self.sources:
                if key in source.documents:
                    # Source documents are trusted only in the repository scope
                    # that produced them; never relabel a foreign snapshot.
                    if source.store is None or source.store.scope != store.scope:
                        self.valid = False
                        return None
                    self.observe(repository, {key: source.documents[key]})
                    break
        if key in self.documents:
            document = self.documents[key]
            return document.get('version') if isinstance(document, dict) else None
        if key in self.versions:
            return self.versions[key]
        try:
            version = repository.assignment_version(identity)
        except Exception:
            return None
        if type(version) is not int or version < 1:
            return None  # no version witness, e.g. a legacy or unavailable row
        # Do not admit this temporary version until the row's scope is checked.
        return version

    def assignment_snapshot(self, identity, version):
        """Copy an already admitted source document, or leave a point read to the caller.

        Sources contain only rows selected by the current work-evidence read.
        The caller must still check owner/tenant/project/binding, and the final
        versioned storage witness must succeed before the snapshot is exposed.
        """
        from copy import deepcopy
        document = self.documents.get(('assignments', identity))
        if document is None:
            return None
        record = ((document.get('value') or {}).get('record') if isinstance(document, dict) else None)
        if (not isinstance(record, dict) or record.get('id') != identity
                or document.get('version') != version):
            self.valid = False
            return None
        return deepcopy(record)

    def assignment_read(self, identity, row, version):
        """Admit the version only after owner/tenant/project/binding checks."""
        key = ('assignments', identity)
        document = self.documents.get(key, _MISSING)
        if document is not _MISSING:
            record = ((document or {}).get('value') or {}).get('record')
            if record != row or document.get('version') != version:
                self.valid = False
        else:
            old = self.versions.get(key)
            if old is not None and old != version:
                self.valid = False
            self.versions[key] = version

    def covers(self, work_evidence):
        groups = [work_evidence] + list(work_evidence.get('additionalRequests') or [])
        return all(('assignments', row.get('assignmentId')) in self.documents
                   for group in groups for row in group.get('rows') or ())

    def verify(self):
        return verify_witnesses(self)[0]


def verify_witnesses(*witnesses):
    """Recheck independent evidence groups in one final owned storage exchange."""
    valid = [witness.valid for witness in witnesses]
    identities = set()
    store = None
    for index, witness in enumerate(witnesses):
        try:
            if valid[index] and not all(check() for check in witness.checks):
                valid[index] = False
        except Exception:
            valid[index] = False
        needed = set(witness.documents) | set(witness.versions)
        if not needed:
            continue
        if witness.store is None or (store is not None and store.scope != witness.store.scope):
            valid[index] = False
            continue
        store = witness.store
        identities.update(needed)
    if not identities:
        return valid
    try:
        current = store.get_many(identities)
    except Exception:
        return [False if witness.documents or witness.versions else status
                for witness, status in zip(witnesses, valid)]
    for index, witness in enumerate(witnesses):
        if (any(current.get(key, _MISSING) != document for key, document in witness.documents.items())
                or any(not isinstance(current.get(key), dict) or current[key].get('version') != version
                       for key, version in witness.versions.items())):
            valid[index] = False
    return valid


_MISSING = object()
