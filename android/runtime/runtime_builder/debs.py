"""Ubuntu archive metadata, dependency closure and dpkg registration (README §5)."""
from __future__ import annotations

from dataclasses import dataclass, field
import io
import lzma
import os
import subprocess
import tarfile

from .elf import _call_rust
from .tree import Tree, TreeError

DPKG_STATUS = 'var/lib/dpkg/status'
DPKG_INFO = 'var/lib/dpkg/info'
STATUS_FIELD_ORDER = (
    'Package', 'Essential', 'Protected', 'Status', 'Priority', 'Section',
    'Installed-Size', 'Origin', 'Maintainer', 'Bugs', 'Architecture',
    'Multi-Arch', 'Source', 'Version', 'Config-Version', 'Replaces',
    'Provides', 'Depends', 'Pre-Depends', 'Recommends', 'Suggests', 'Breaks',
    'Conflicts', 'Enhances', 'Conffiles', 'Description', 'Triggers-Pending',
    'Triggers-Awaited',
)


class ArchiveError(RuntimeError):
    """Archive metadata or a package cannot be used as pinned."""


def parse_deb822(text: str) -> list[dict[str, str]]:
    return _call_rust('android.parse_deb822', {'text': text}, error_cls=ArchiveError)


def format_deb822(stanza: dict[str, str]) -> str:
    return _call_rust('android.format_deb822', {'stanza': stanza}, error_cls=ArchiveError)


def compare_versions(left: str, right: str) -> int:
    return _call_rust('android.compare_debian_versions', {'left': left, 'right': right})


def version_satisfies(version: str, operator: str, wanted: str) -> bool:
    return _call_rust('android.version_satisfies', {
        'version': version, 'operator': operator, 'wanted': wanted,
    })


@dataclass(frozen=True)
class Relation:
    name: str
    operator: str = ''
    version: str = ''


def parse_relations(value: str) -> list[list[Relation]]:
    groups = _call_rust('android.parse_relations', {'value': value}, error_cls=ArchiveError)
    return [[Relation(r['name'], r['operator'], r['version']) for r in group] for group in groups]


def verify_inrelease(data: bytes, keyring: str) -> None:
    """gpgv-verify a clearsigned InRelease file against ``keyring``."""
    result = subprocess.run(
        ['gpgv', '--keyring', keyring, '-'], input=data, capture_output=True, check=False)
    if result.returncode != 0:
        raise ArchiveError('InRelease signature verification failed: '
                           + result.stderr.decode('utf-8', 'replace').strip())


def inrelease_sha256(data: bytes) -> dict[str, tuple[str, int]]:
    table = _call_rust(
        'android.inrelease_sha256', {'text': data.decode('utf-8')}, error_cls=ArchiveError
    )
    return {path: (row[0], row[1]) for path, row in table.items()}


def load_packages_index(compressed: bytes) -> list[dict[str, str]]:
    return parse_deb822(lzma.decompress(compressed).decode('utf-8'))


@dataclass
class Candidate:
    stanza: dict[str, str]
    suite: str

    @property
    def name(self) -> str:
        return self.stanza['Package']

    @property
    def version(self) -> str:
        return self.stanza['Version']


@dataclass
class Installed:
    """Name -> version of installed packages, plus what they provide."""
    versions: dict[str, str] = field(default_factory=dict)
    provides: dict[str, list[tuple[str, str]]] = field(default_factory=dict)

    def add(self, stanza: dict[str, str]) -> None:
        name, version = stanza['Package'], stanza['Version']
        self.versions[name] = version
        for virtual, providers in self.provides.items():
            self.provides[virtual] = [row for row in providers if row[0] != name]
        for group in parse_relations(stanza.get('Provides', '')):
            for relation in group:
                self.provides.setdefault(relation.name, []).append((name, relation.version))

    def satisfies(self, relation: Relation) -> bool:
        version = self.versions.get(relation.name)
        if version is not None and (
                not relation.operator or version_satisfies(version, relation.operator, relation.version)):
            return True
        for _provider, provided in self.provides.get(relation.name, []):
            if not relation.operator or (provided and version_satisfies(
                    provided, relation.operator, relation.version)):
                return True
        return False


def installed_from_status(text: str) -> Installed:
    res = _call_rust('android.installed_from_status', {'text': text}, error_cls=ArchiveError)
    return Installed(
        res['versions'], {k: [tuple(row) for row in v] for k, v in res['provides'].items()}
    )


def best_candidates(indexes: dict[str, list[dict[str, str]]], architecture: str) -> dict[str, Candidate]:
    res = _call_rust(
        'android.best_candidates',
        {'indexes': indexes, 'architecture': architecture},
        error_cls=ArchiveError,
    )
    return {name: Candidate(row['stanza'], row['suite']) for name, row in res.items()}


def resolve_closure(requested: list[str], installed: Installed,
                    candidates: dict[str, Candidate]) -> list[Candidate]:
    rows = _call_rust(
        'android.resolve_closure',
        {
            'requested': requested,
            'installed': {
                'versions': installed.versions,
                'provides': {k: [list(p) for p in v] for k, v in installed.provides.items()},
            },
            'candidates': {k: {'stanza': c.stanza, 'suite': c.suite} for k, c in candidates.items()},
        },
        error_cls=ArchiveError,
    )
    return [Candidate(row['stanza'], row['suite']) for row in rows]


def _dpkg_deb(flag: str, deb: str) -> bytes:
    result = subprocess.run(['dpkg-deb', flag, deb], capture_output=True, check=False)
    if result.returncode != 0:
        raise ArchiveError(f'dpkg-deb {flag} {deb}: {result.stderr.decode("utf-8", "replace").strip()}')
    return result.stdout


@dataclass
class InstalledPackage:
    name: str
    version: str
    status_stanza: dict[str, str]
    info_files: dict[str, bytes]
    paths: list[str]


@dataclass(frozen=True)
class PathFilter:
    rules: tuple[tuple[bool, str], ...] = ()

    def skips(self, path: str, member: tarfile.TarInfo) -> bool:
        return _call_rust('android.path_filter_skips', {
            'rules': [[inc, pat] for inc, pat in self.rules],
            'path': path,
            'is_dir_or_sym': bool(member.isdir() or member.issym()),
        })


def dpkg_path_filter(tree: Tree) -> PathFilter:
    prefix = 'etc/dpkg/dpkg.cfg.d/'
    paths = [
        os.fspath(tree.get(p).source)
        for p in sorted(p for p in tree.entries if p.startswith(prefix))
        if tree.get(p).type == 'file'
    ]
    rows = _call_rust('android.path_filter_parse', {'paths': paths})
    return PathFilter(tuple((bool(inc), pat) for inc, pat in rows))


def install_deb(tree: Tree, deb: str, architecture: str,
                path_filter: PathFilter | None = None) -> InstalledPackage:
    control_members: dict[str, bytes] = {}
    with tarfile.open(fileobj=io.BytesIO(_dpkg_deb('--ctrl-tarfile', deb))) as control_tar:
        for member in control_tar:
            if member.isfile():
                name = member.name[2:] if member.name.startswith('./') else member.name
                control_members[name] = control_tar.extractfile(member).read()
    control_text = control_members.pop('control').decode('utf-8')
    with tarfile.open(fileobj=io.BytesIO(_dpkg_deb('--fsys-tarfile', deb))) as data_tar:
        try:
            shipped = tree.import_tar(data_tar, follow_parent_links=True,
                                      skip=path_filter.skips if path_filter else None)
        except TreeError as error:
            pkg_name = parse_deb822(control_text)[0]['Package']
            raise ArchiveError(f'{pkg_name}: {error}') from error

    plan = _call_rust(
        'android.plan_deb_registration',
        {
            'control_text': control_text,
            'architecture': architecture,
            'shipped': shipped,
            'conffiles_text': control_members.get('conffiles', b'').decode('utf-8'),
            'symlinks': {k: e.target for k, e in tree.entries.items() if e.type == 'symlink'},
            'file_sources': {k: os.fspath(e.source) for k, e in tree.entries.items()
                             if e.type == 'file' and e.source is not None},
        },
        error_cls=ArchiveError,
    )
    stem = plan['stem']
    info_files: dict[str, bytes] = {
        f'{stem}.list': plan['list_text'].encode('utf-8'),
        **{f'{stem}.{member}': content for member, content in sorted(control_members.items())},
    }
    return InstalledPackage(plan['name'], plan['version'], plan['status_stanza'], info_files, shipped)


def info_stem(tree: Tree, package: str, architecture: str) -> str | None:
    for stem in (package, f'{package}:{architecture}'):
        if tree.get(f'{DPKG_INFO}/{stem}.list') is not None:
            return stem
    return None


def remove_installed(tree: Tree, package: str, architecture: str) -> None:
    stem = info_stem(tree, package, architecture)
    if stem is None:
        raise ArchiveError(f'{package} has no dpkg file list to upgrade from')
    paths = _call_rust('android.plan_remove_installed', {
        'list_path': os.fspath(tree.get(f'{DPKG_INFO}/{stem}.list').source),
        'stem': stem,
        'symlinks': {k: e.target for k, e in tree.entries.items() if e.type == 'symlink'},
        'entry_types': {k: e.type for k, e in tree.entries.items()},
    })
    for path in paths:
        tree.remove(path)


def diverted_paths(tree: Tree) -> set[str]:
    entry = tree.get('var/lib/dpkg/diversions')
    if entry is None:
        return set()
    return set(_call_rust('android.parse_diversions', {'path': os.fspath(entry.source)}))


def unpack_packages(tree: Tree, debs: list[tuple[str, str]], architecture: str) -> list[InstalledPackage]:
    upgraded = {name for name, _deb in debs if info_stem(tree, name, architecture)}
    for name in sorted(upgraded):
        remove_installed(tree, name, architecture)
    diverted = diverted_paths(tree)
    path_filter = dpkg_path_filter(tree)
    installed = []
    for name, deb in debs:
        package = install_deb(tree, deb, architecture, path_filter)
        if package.name != name:
            raise ArchiveError(f'{deb} contains {package.name}, pinned as {name}')
        clash = sorted(f'/{path}' for path in package.paths if f'/{path}' in diverted)
        if clash:
            raise ArchiveError(f'{name} ships diverted paths: {", ".join(clash)}')
        installed.append(package)
    register(tree, installed, upgraded)
    register_trigger_interests(tree, installed)
    return installed


def register_trigger_interests(tree: Tree, packages: list[InstalledPackage]) -> None:
    pkg_triggers = []
    for package in packages:
        stem = next((name[:-len('.triggers')] for name in package.info_files
                     if name.endswith('.triggers')), None)
        if stem is not None:
            pkg_triggers.append({
                'name': package.name,
                'triggers': package.info_files[f'{stem}.triggers'].decode('utf-8'),
            })
    if not pkg_triggers:
        return
    existing_paths = {
        path: os.fspath(entry.source)
        for path, entry in tree.entries.items()
        if path.startswith('var/lib/dpkg/triggers/') and entry.type == 'file'
    }
    updates = _call_rust('android.parse_trigger_interests', {
        'packages': pkg_triggers, 'existing_paths': existing_paths,
    })
    for path, content in updates.items():
        tree.add_bytes(path, content.encode('utf-8'), 0o644, replace=True)


def order_status_fields(stanza: dict[str, str]) -> dict[str, str]:
    return _call_rust('android.order_status_fields', {'stanza': stanza})


def register(tree: Tree, packages: list[InstalledPackage], upgraded: set[str]) -> None:
    status = tree.get(DPKG_STATUS)
    if status is None or status.type != 'file':
        raise ArchiveError(f'the base has no {DPKG_STATUS}')
    text = _call_rust(
        'android.merge_status_stanzas',
        {
            'status_path': os.fspath(status.source),
            'new_stanzas': [package.status_stanza for package in packages],
            'upgraded': sorted(upgraded),
        },
        error_cls=ArchiveError,
    )
    tree.add_bytes(DPKG_STATUS, text.encode('utf-8'), status.mode, replace=True)
    for package in packages:
        for name, content in package.info_files.items():
            mode = 0o755 if name.rsplit('.', 1)[-1] in (
                'preinst', 'postinst', 'prerm', 'postrm', 'config') else 0o644
            tree.add_bytes(f'{DPKG_INFO}/{name}', content, mode)
