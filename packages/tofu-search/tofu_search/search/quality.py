"""Search observation quality, separate from fetch admission and ranking.

Entry points enforce explicit site constraints and annotate lexical evidence.
No network, model, mutable global state or host dependencies are used. A lexical
miss is uncertainty, never a semantic rejection or proof of nonexistence.
"""
import re
from urllib.parse import urlsplit

from tofu_search.lexical import matching_text, query_subject
from tofu_search.search.prefetch_gate import query_terms
from tofu_search.search.prefetch_gate import result_terms as result_terms
from tofu_search.search.rerank import _tokenize

_SITE = re.compile(r"(?<![\w:])(?P<excluded>-)?site:(?P<scope>[^\s()]+)", re.I)


def _mask_quoted_text(text):
    """Hide quoted operators while preserving positions and quote boundaries."""
    return re.sub(r'"[^"]*"', lambda match: '"' + ' ' * (len(match.group()) - 2) + '"',
                  text or '')


def site_scopes(query):
    """Only unambiguous standalone site operators constrain result URLs.

    Positive scopes form a union (supports OR); exclusions always apply.
    Query groups with different site/term branches remain engine-owned.
    """
    text = query or ''
    matches = [m for m in _SITE.finditer(text) if text[:m.start()].count('"') % 2 == 0]
    operators = _mask_quoted_text(text)
    if re.search(r'\bOR\b', operators):
        # A site operator outside a parenthesized disjunction is global.
        prefix = operators.split('(', 1)[0] if '(' in operators else ''
        global_scope = bool(_SITE.search(prefix))
        branches = re.split(r'\bOR\b', operators)
        if not global_scope and any(not _SITE.search(branch) for branch in branches):
            return []  # ambiguous branch-local scopes remain engine-owned
    return [(bool(m['excluded']), m['scope'].strip('"\'')) for m in matches]


def matches_site_constraints(url, scopes):
    if not scopes:
        return True
    try:
        target = urlsplit(url)
        host = (target.hostname or '').lower().rstrip('.')
        positive, negative = [], []
        for excluded, scope in scopes:
            parsed = urlsplit(scope if '://' in scope else 'https://' + scope)
            domain = (parsed.hostname or '').lower().rstrip('.')
            if not domain:
                continue
            matches = (host == domain or host.endswith('.' + domain))
            path = parsed.path.rstrip('/')
            if path:
                matches = matches and (target.path == path or target.path.startswith(path + '/'))
            (negative if excluded else positive).append(matches)
        return not any(negative) and (not positive or any(positive))
    except ValueError:
        return False


_GENERIC_TERMS = frozenset({
    'github', 'search', 'results', 'result', 'server', 'summary', 'documentation',
    'docs', 'homepage', 'website', 'official', 'page', 'mcp',
})
_LINKS_HEADER = '--- Page Links ---'
_IDENTIFIER = re.compile(r'\b(?:[A-Za-z0-9]+[-_][A-Za-z0-9_-]+|'
                         r'[A-Za-z]+\d[A-Za-z0-9]*|[A-Z]{2,8})\b')
_DISTINCTIVE_IDENTIFIER = re.compile(
    r'\b(?:[A-Za-z0-9]+[-_][A-Za-z0-9_-]+|'
    r'[A-Za-z]+\d[A-Za-z0-9]*|'
    r'[A-Za-z]+[A-Z][A-Za-z0-9]*|'
    r'[A-Z]{2,8})\b')
_QUOTED_PART = re.compile(r'(?:[+-]?[A-Za-z]+:|[+-])?"[^"]*"')
_SYMBOLIC_IDENTIFIER = re.compile(
    r'(?<!\w)[A-Za-z][A-Za-z0-9]*(?:\+\+|#)[0-9]*(?![\w+#])')
_ABSOLUTE_PATH = re.compile(r'/(?:[^/\s]+/)*[^/\s]+/?')
_GENERIC_IDENTIFIER_TERMS = _GENERIC_TERMS | frozenset({
    'api', 'cpu', 'gpu', 'http', 'https', 'sql', 'json', 'html', 'css', 'url',
    'sdk', 'cli', 'llm', 'ai', 'os', 'ui', 'ux', 'id',
})


def fetched_body(result):
    """Full fetched BODY, excluding the extractor's appended link inventory.

    No passage/rerank truncation: evidence late in a document still counts.
    This cannot identify arbitrary footer prose; only explicit link inventories
    have a reliable extraction boundary.
    """
    return (result.get('full_content') or '').split(_LINKS_HEADER, 1)[0].strip()


def _normalized(text):
    return matching_text(text)


def _contains_subject(subject, text):
    normalized = _normalized(subject)
    return bool(normalized and f' {normalized} ' in f' {_normalized(text)} ')


def _quoted_subjects(query):
    return [m.group()[1:-1] for m in _QUOTED_PART.finditer(query or '')
            if m.group().startswith('"')]


def _subject_anchors(query):
    # Preserve quoted phrases before syntax removal; operator operands never
    # become identifiers. Hyphen/underscore/space variants share normalization.
    # Use the same identifier grammar as query_identifiers: dropping camel-case
    # names here made vLLM/macOS/JAX invisible in an observed body, so a
    # translated page that names the requested product stayed weak_match.
    phrases = _quoted_subjects(query)
    identifiers = _DISTINCTIVE_IDENTIFIER.findall(query_subject(query))
    return [s for s in phrases + identifiers if query_terms('"' + s + '"')]


def _is_distinctive_subject(subject):
    """Recognize structural identifiers, not quoted prose by quotation alone."""
    value = str(subject or '').strip()
    if not value or value.lower() in _GENERIC_IDENTIFIER_TERMS:
        return False
    if (_DISTINCTIVE_IDENTIFIER.fullmatch(value) or _SYMBOLIC_IDENTIFIER.fullmatch(value)
            or _ABSOLUTE_PATH.fullmatch(value)):
        return True
    try:
        parsed = urlsplit(value)
        return bool(parsed.scheme.lower() in ('http', 'https') and parsed.hostname
                    and not any(char.isspace() for char in value))
    except ValueError:
        return False


def _serp_identifier_query(query):
    """Mask ambiguous quoted prose while retaining strong embedded tokens.

    A hyphenated word in a multiword quote can be prose (e.g. state-of-the-art),
    not an identifier. Digits, underscores and internal capitals preserve model
    and product notation without attempting to interpret a phrase's language.
    The original query and literal evidence are never changed.
    """
    def mask(match):
        part = match.group()
        if not part.startswith('"') or not any(c.isspace() for c in part[1:-1]):
            return part
        words = _DISTINCTIVE_IDENTIFIER.findall(part[1:-1])
        strong = [word for word in words if any(c.isdigit() for c in word)
                  or '_' in word or re.search(r'[a-z][A-Z]', word)]
        strong.extend(_SYMBOLIC_IDENTIFIER.findall(part[1:-1]))
        return ' ' + ' '.join(strong) + ' '
    return _QUOTED_PART.sub(mask, query or '')


def query_identifiers(query):
    """Structured query tokens whose total absence marks a SERP unrelated.

    Standalone composite/model/camel-case tokens, symbolic code names, absolute
    paths and URLs can provide engine-health evidence. A multiword quotation is
    not itself such an identifier: translated or paraphrased results may omit
    it. Literal matching elsewhere still uses the original, unmodified query.
    """
    gate_query = _serp_identifier_query(query)
    identifiers = []
    subject_query = query_subject(gate_query)
    subjects = (_DISTINCTIVE_IDENTIFIER.findall(subject_query)
                + _SYMBOLIC_IDENTIFIER.findall(subject_query))
    subjects.extend(part for part in subject_query.split()
                    if _ABSOLUTE_PATH.fullmatch(part)
                    or part.lower().startswith(('http://', 'https://')))
    for subject in subjects:
        if _is_distinctive_subject(subject) and subject not in identifiers:
            identifiers.append(subject)
    for subject in _quoted_subjects(gate_query):
        if _is_distinctive_subject(subject) and subject not in identifiers:
            identifiers.append(subject)
    return identifiers


def unrelated_serp_evidence(query, results):
    """Evidence that a whole engine batch shares no distinctive query token.

    Returns ``None`` unless the query names at least one identifier and not a
    single row's title, snippet, destination URL or received provider body
    contains any of them. That is the shape of an engine's locale/anti-bot
    fallback page (trending or regional content served under the requested
    query), never a judgement that the subject does not exist. This is
    lexical engine-health evidence only; per-row relevance still does not
    treat URLs as subject evidence.
    """
    rows = [row for row in (results or ()) if isinstance(row, dict)]
    identifiers = query_identifiers(query)
    if not rows or not identifiers:
        return None
    # Each OR branch is an alternative. An identifier in only one branch is
    # not a mandatory subject in the others. For grouped/ambiguous expressions
    # this may retain noise as candidates, but cannot falsely reject a branch.
    text = query or ''
    operators = list(re.finditer(r'\bOR\b', _mask_quoted_text(text)))
    if operators:
        starts = [0] + [match.end() for match in operators]
        ends = [match.start() for match in operators] + [len(text)]
        if any(not query_identifiers(text[start:end])
               for start, end in zip(starts, ends, strict=True)):
            return None
    titles = [str(row.get('title') or '') for row in rows]
    # This decides whether the engine answered the query at all, not whether a
    # row is relevant: a provider-crawled body or destination URL that names a
    # distinctive identifier proves the engine did search it. (Per-row
    # relevance still treats URLs as non-evidence.) Normalize each row once.
    normalized = [
        ' ' + _normalized(' '.join((
            title,
            str(row.get('snippet') or ''),
            str(row.get('url') or ''),
            str(row.get('full_content') or ''),
        ))) + ' '
        for title, row in zip(titles, rows, strict=True)
    ]
    normalized_ids = [f" {_normalized(subject)} " for subject in identifiers]
    if any(identifier in row for identifier in normalized_ids for row in normalized):
        return None
    return {
        'reason': 'unrelated_serp',
        'query': str(query or ''),
        'identifiers': identifiers,
        'result_count': len(rows),
        'titles': [title[:160] for title in titles[:5]],
    }


def _classify_text(query, text):
    terms = query_terms(query)
    matched = terms & set(_tokenize(text))
    subjects = _subject_anchors(query)
    anchors = [s for s in subjects if _contains_subject(s, text)]
    identifier_subjects = [s for s in subjects if any(c.isdigit() for c in s)]
    identifier_present = not identifier_subjects or any(s in anchors for s in identifier_subjects)
    # A generic shared term such as "atomics" cannot verify a different
    # symbolic language. Evaluate in this source, not the URL or Page Links.
    symbolic = _SYMBOLIC_IDENTIFIER.findall(query_subject(_serp_identifier_query(query)))
    symbolic_present = not symbolic or any(_contains_subject(s, text) for s in symbolic)
    quoted = set(_quoted_subjects(query))
    # Bare all-caps generic acronyms (API, CPU, ...) cannot independently
    # establish a substantive multi-term subject. Concrete model IDs, quoted
    # subjects and composite identifiers remain useful anchors.
    subject_present = any(query_terms(s) - _GENERIC_TERMS and (
        s in quoted or any(c.isdigit() for c in s) or '-' in s or '_' in s
        or len(terms) <= 2) for s in anchors)
    coverage = len(matched) / len(terms) if terms else 0.0
    # Short subjects need no universal exact-AND. Longer queries need either
    # concrete subject evidence or multiple terms with meaningful coverage.
    # Term overlap cannot establish a quoted phrase when its literal is absent
    # or reordered. Alternative OR branches are assessed separately below.
    quoted_present = all(_contains_subject(subject, text) for subject in quoted)
    strong = identifier_present and symbolic_present and quoted_present and (subject_present or bool(matched and (
        (len(terms) <= 2 and not quoted) or
        (len(matched) >= 2 and coverage >= 0.4 and
         (len(terms) < 4 or matched - _GENERIC_TERMS)))))
    return {
        'status': 'lexical_match' if strong else 'weak_match' if matched else 'unverified',
        'matched_terms': sorted(matched),
        'query_terms': sorted(terms),
        'coverage': round(coverage, 4),
        'matched_subjects': sorted(set(anchors)),
    }


def _classify_source(query, text):
    evidence = _classify_text(query, text)
    # Simple disjunctions are alternatives, not an exact-AND requirement.
    # Never split OR inside quotes or parenthesized mixed-scope expressions.
    if '(' not in (query or '') and ')' not in (query or ''):
        branches = re.split(r'\s+OR\s+(?=(?:[^\"]*\"[^\"]*\")*[^\"]*$)', query or '')
        if len(branches) > 1:
            statuses = [_classify_text(branch, text)['status'] for branch in branches]
            if 'lexical_match' in statuses:
                evidence['status'] = 'lexical_match'
    return evidence


def _script_families(text):
    """Script families precise enough to distinguish Han, Kana and Hangul.

    One shared ``east_asian`` family made a Chinese query and a Japanese page
    look same-language, so the fetched-body uncertainty path never applied.
    """
    families = set()
    for pattern, family in (
        (r'[A-Za-z]', 'latin'),
        (r'[\u3400-\u4dbf\u4e00-\u9fff]', 'han'),
        (r'[\u3040-\u309f\u30a0-\u30ff]', 'kana'),
        (r'[\uac00-\ud7af]', 'hangul'),
        (r'[\u0400-\u052f]', 'cyrillic'),
        (r'[\u0600-\u06ff]', 'arabic'),
        (r'[\u0900-\u097f]', 'devanagari'),
    ):
        if re.search(pattern, text or ''):
            families.add(family)
    return families


_COLLECTION_ACTIONS = frozenset({'watch', 'browse', 'explore', 'discover', 'search'})
_COLLECTION_KINDS = frozenset({'reels', 'videos', 'posts', 'photos', 'images', 'results', 'clips'})
_COLLECTION_WORDS = _COLLECTION_ACTIONS | _COLLECTION_KINDS | frozenset({
    'a', 'an', 'and', 'about', 'around', 'for', 'from', 'in', 'of', 'on', 'the',
    'to', 'with', 'people', 'world', 'related', 'popular', 'trending', 'short', 'more',
})


def _query_only_collection(result, query):
    """Recognize query repetition plus English collection boilerplate only.

    Require complete subject coverage in both fields and a collection action
    and kind beyond the query itself. Keep raw normalized words for the novelty
    check: stop-word removal would erase new negations or spelled-out numbers.
    Any additional name, value, qualification or unsupported wording fails open.
    """
    terms = query_terms(query)
    if len(terms) < 3:
        return False
    title = str(result.get('title') or '')
    snippet = str(result.get('snippet') or '')
    if not (terms <= set(_tokenize(title)) and terms <= set(_tokenize(snippet))):
        return False
    subject_words = set(_normalized(query_subject(query)).split()) | terms
    title_extra = set(_normalized(title).split()) - subject_words
    snippet_extra = set(_normalized(snippet).split()) - subject_words
    return bool(snippet_extra & _COLLECTION_ACTIONS and snippet_extra & _COLLECTION_KINDS
                and not (title_extra | snippet_extra) - _COLLECTION_WORDS)


def classify_relevance(result, query):
    """Return explainable lexical observations, never semantic judgments.

    SERP and body evidence are independent; Page Links are diagnostic only.
    A fetch success alone cannot upgrade relevance. A miss (including a
    cross-language miss) remains unverified, not rejected. URLs do not count
    as subject evidence. The returned mapping is JSON-serializable.
    """
    serp = _classify_source(query, f"{result.get('title') or ''}\n{result.get('snippet') or ''}")
    if _query_only_collection(result, query):
        serp['status'] = 'unverified'
        serp['query_echo_only'] = True
    body = _classify_source(query, fetched_body(result))
    content = result.get('full_content') or ''
    links = content.split(_LINKS_HEADER, 1)[1] if _LINKS_HEADER in content else ''
    link_evidence = _classify_source(query, links)
    sources = {'serp': serp, 'body': body}
    status = next((label for label in ('lexical_match', 'weak_match', 'unverified')
                   if any(e['status'] == label for e in sources.values())))
    terms = query_terms(query)
    matched = set(serp['matched_terms']) | set(body['matched_terms'])
    body_scripts = _script_families(fetched_body(result))
    query_scripts = _script_families(query_subject(query))
    return {
        'status': status,
        'query_terms': sorted(terms),
        'matched_terms': sorted(matched),
        'coverage': round(len(matched) / len(terms), 4) if terms else 0.0,
        'sources': sources,
        'links': link_evidence,
        'body_present': bool(fetched_body(result)),

        # Different-script text is explicitly uncertain, not automatically
        # relevant. Keep it accessible without penalizing a partial overlap.
        # A shared Latin product name must not hide the query's other script.
        'cross_language': bool(body_scripts and body_scripts != query_scripts),
    }


def is_established_evidence(result):
    """Whether an annotated result may be delivered as evidence, not a candidate.

    Weak or absent lexical evidence leaves a result an unverified candidate.
    For unquoted, non-identifier queries the existing cross-language fetched-body
    path keeps uncertain material readable; a quotation requires its literal,
    and a structured subject requires that identifier in the observed body.
    """
    if result.get('relevance') not in ('weak_match', 'unverified'):
        return True
    evidence = result.get('relevance_evidence') or {}
    # Neither a different script nor fetching establishes a quoted literal.
    # In a mixed batch, a useful row must not promote a completely unrelated
    # cross-script page to the primary result pool.
    query = evidence.get('query')
    if _quoted_subjects(query):
        return False
    identifiers = query_identifiers(query)
    if identifiers:
        # A translated page can name the requested model/product while sharing
        # none of the query's other terms. Require that identifier in the
        # observed body; every other structured subject stays a candidate.
        body = fetched_body(result)
        return any(_contains_subject(identifier, body) for identifier in identifiers)
    return bool(result.get('full_content') and evidence.get('cross_language'))


def annotate_relevance(result, query):
    """Mutate and return the same result; safe to repeat after fetching.

    ``relevance`` retains its string API, adding ``weak_match`` for partial
    evidence. ``relevance_evidence`` explains concrete terms and source coverage.
    """
    evidence = classify_relevance(result, query)
    # Keep the provider and exact query beside the verdict so a delivered row
    # explains where it came from even after formatting/compaction.
    evidence['provider'] = str(result.get('source') or '')
    evidence['query'] = str(query or '')
    result['relevance'] = evidence['status']
    result['relevance_evidence'] = evidence
    return result
