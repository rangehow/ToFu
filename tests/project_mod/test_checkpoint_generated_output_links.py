"""Task capture never versions a link that stands in for generated frontend output.

A worker that needs a built frontend for its tests may link ``static/vite`` to
another checkout's build. A directory-only ignore rule (``static/vite/``) does
not match a symlink, so ``add -A`` staged the link; landing it then met the
shared checkout's real, ignored build directory ("a directory or special file
is in the way"). The repository's own ignore rules must cover the link.
"""
import os
import shutil
import subprocess
from pathlib import Path

import pytest

from lib import integration_control as ic

pytestmark = pytest.mark.unit

REPO = Path(__file__).resolve().parents[2]
# A git tree path of the temporary checkout below, not a repository file.
_AUDIT_SYNTHETIC_REPO_PATHS = ('static/new.css',)


def git(root, *args):
    return subprocess.run(['git', '-C', str(root), '-c', 'user.name=t',
                           '-c', 'user.email=t@example.invalid', *args],
                          check=True, capture_output=True, text=True, timeout=60).stdout


@pytest.mark.parametrize('kind', ['link', 'directory'])
def test_capture_never_stages_generated_vite_output(tmp_path, kind):
    root = tmp_path / 'checkout'
    (root / 'static').mkdir(parents=True)
    shutil.copyfile(REPO / '.gitignore', root / '.gitignore')
    (root / 'static' / 'styles.css').write_text('body {}\n', encoding='utf-8')
    git(root, 'init', '-q')
    git(root, 'add', '.')
    git(root, 'commit', '-qm', 'base')
    build = tmp_path / 'shared-build'
    (build / 'assets').mkdir(parents=True)
    (build / 'manifest.json').write_text('{}', encoding='utf-8')
    if kind == 'link':
        os.symlink(build, root / 'static' / 'vite')
    else:
        shutil.copytree(build, root / 'static' / 'vite')
    (root / 'static' / 'new.css').write_text('p {}\n', encoding='utf-8')

    tree = ic._alternate_index_tree(root, git(root, 'rev-parse', 'HEAD').strip(),
                                    str(tmp_path / 'index'))

    paths = set(git(root, 'ls-tree', '-r', '--name-only', tree).split())
    assert 'static/new.css' in paths
    assert not any(path == 'static/vite' or path.startswith('static/vite/') for path in paths)


def test_capture_restores_a_tracked_vite_graph_from_the_parent(tmp_path):
    """A build rewrites tracked manifests and adds chunks; the checkpoint keeps the parent's."""
    root = tmp_path / 'checkout'
    (root / 'static/vite/assets').mkdir(parents=True)
    shutil.copyfile(REPO / '.gitignore', root / '.gitignore')
    (root / 'static/styles.css').write_text('body {}\n', encoding='utf-8')
    (root / 'static/vite/manifest.json').write_text('{"base": true}\n', encoding='utf-8')
    (root / 'static/vite/assets/main-base.js').write_text('export {};\n', encoding='utf-8')
    git(root, 'init', '-q')
    git(root, 'add', '.')
    git(root, 'add', '-f', 'static/vite')
    git(root, 'commit', '-qm', 'base')
    parent = git(root, 'rev-parse', 'HEAD').strip()
    (root / 'static/vite/manifest.json').write_text('{"worktree": true}\n', encoding='utf-8')
    (root / 'static/vite/assets/main-worktree.js').write_text('export {};\n', encoding='utf-8')
    (root / 'frontend.ts').write_text('export const task = 1;\n', encoding='utf-8')

    tree = ic._alternate_index_tree(root, parent, str(tmp_path / 'index'))

    paths = set(git(root, 'ls-tree', '-r', '--name-only', tree).split())
    assert 'frontend.ts' in paths
    assert 'static/vite/manifest.json' in paths
    assert 'static/vite/assets/main-worktree.js' not in paths
    assert git(root, 'show', f'{tree}:static/vite/manifest.json') == '{"base": true}\n'
    assert git(root, 'show', f'{tree}:static/vite/assets/main-base.js') == 'export {};\n'


def test_source_gitignore_does_not_readmit_the_export_only_unignore():
    """The export-only ``!/static/vite/`` block belongs in a published tree, not here."""
    assert '!/static/vite/' not in (REPO / '.gitignore').read_text(encoding='utf-8')
