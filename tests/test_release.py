"""Exercise release checks offline. No Apple identity, GitHub token or real uploads."""

import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import unittest
from zipfile import ZipFile


class Release(unittest.TestCase):
    def setUp(self):
        sandbox = tempfile.TemporaryDirectory()
        self.addCleanup(sandbox.cleanup)
        self.root = Path(sandbox.name) / 'test checkout'
        self.dist = self.root / 'dist'
        self.dist.mkdir(parents=True)
        subprocess.run(['git', 'init', '-q', str(self.root)], check=True)
        self.scripts = self.root / 'scripts'
        self.scripts.mkdir()
        source = Path(__file__).resolve().parents[1]
        for name in ('release-lib.sh', 'bump-version.sh', 'github-release.sh', 'package-cli.sh', 'update-tap.sh',
                     'promote-preview.py', 'notarize.sh'):
            shutil.copy(source / 'scripts' / name, self.scripts)
        shutil.copytree(source / 'packaging/homebrew', self.root / 'packaging/homebrew')
        (self.root / 'Cargo.toml').write_text('[package]\nversion = "0.1.5-r1"\n')
        agent = self.root / 'src/runtime/agent.rs'
        agent.parent.mkdir(parents=True)
        agent.write_text('pub const VERSION: &str = "0.1.5";\n')
        self.archive = self.dist / 'freehandr-0.1.5-r1-linux-x86_64.tar.gz'
        self.archive.write_bytes(b'archive')
        self.log = self.root / 'uploads'

    def script(self, name, *args, **env):
        return subprocess.run([self.scripts / name, *args], cwd=self.root, capture_output=True, text=True,
                              env=dict(PATH=f'{self.scripts}:/usr/bin:/bin', LOG=str(self.log), **env), timeout=15)

    def test_version_bump_without_an_upstream_checkout_uses_the_tracked_version(self):
        result = self.script('bump-version.sh', '--print')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), '0.1.5-r2')

    def command(self, name, body):
        stub = self.scripts / name
        stub.write_text('#!/bin/bash\nset -eu\n' + body + '\n')
        stub.chmod(0o755)

    def github(self):
        self.command('gh', '''
echo "$*" >> "$LOG"
case "$*" in
    api*/commits/main*) echo "${MAIN:-$(git rev-parse HEAD)}" ;;
    api*/commits/HEAD*) echo 0123456789012345678901234567890123456789 ;;
    api*/matching-refs/*) echo "${REF:-}" ;;
    api*visibility*) echo "${VISIBILITY:-public}" ;;
    'release create '*) touch draft ;;
    'release view '*)
        [[ -f draft ]] || exit 1
        if [[ -f freehand-rust-0.1.5-r1.dmg ]]; then shasum -a 256 *.dmg; fi
        shasum -a 256 *.tar.gz SHA256SUMS
        if [[ -n "${CORRUPT:-}" ]]; then echo unexpected; fi ;;
    'release edit '*) [[ -f draft ]] ;;
    *) exit 9 ;;
esac''')

    def test_apple_jobs_use_one_allowlisted_hosted_arm64_image(self):
        source = Path(__file__).resolve().parents[1]
        workflow = (source / '.github/workflows/release.yml').read_text()
        self.assertIn("default: macos-26", workflow)
        self.assertIn("options: [macos-26, macos-15]", workflow)
        # API callers cannot inject a runner label into a job that receives signing credentials.
        choice = "inputs.macos_image == 'macos-15' && 'macos-15' || 'macos-26'"
        self.assertIn('runs-on: &apple-host ', workflow)
        self.assertIn(choice, workflow)
        self.assertEqual(workflow.count('runs-on: *apple-host'), 2)
        self.assertEqual(workflow.count('environment: apple-signing'), 3)

    def test_private_preview_never_falls_back_to_uploading_a_plain_package(self):
        source = Path(__file__).resolve().parents[1]
        workflow = (source / '.github/workflows/release.yml').read_text()
        self.assertIn('private-preview', workflow)
        suffix = "${{ env.PACKAGE_SUFFIX }}"
        self.assertEqual(workflow.count("path: dist/*.dmg" + suffix), 2)
        self.assertIn("path: dist/*.tar.gz" + suffix, workflow)
        for phase in ('linux', 'signed', 'macos'):
            self.assertIn(f'run: scripts/preview-age.sh {phase}', workflow)
        self.assertIn('run: scripts/preview-age.sh open', workflow)
        self.assertIn('if: inputs.destination == \'private-preview\'', workflow)
        shutil.copy(source / 'scripts/preview-age.sh', self.scripts)
        env = dict(RUNNER_TEMP=str(self.root), PREVIEW_RECIPIENT='age1local')
        age = self.root / 'preview-age/age'
        age.parent.mkdir()
        age.write_text("""#!/bin/bash
set -e
case "$1" in
    -r) [[ "$2" == age1local || "$2" == age1intermediate ]] || exit 1
        if [[ $# -gt 2 ]]; then printf 'encrypted %s' "$2" > "$4"; fi ;;
    -d) [[ "$(cat "$3")" == local ]] && printf 'image' > "$5" ;;
    *) exit 1 ;;
esac
""")
        age.chmod(0o755)
        keygen = age.with_name('age-keygen')
        keygen.write_text('#!/bin/bash\n[[ "$(cat)" == local ]] && echo age1intermediate\n')
        keygen.chmod(0o755)

        def run(phase, **extra):
            return self.script('preview-age.sh', phase, **{**env, **extra})

        self.assertNotEqual(run('check', PREVIEW_RECIPIENT='').returncode, 0)
        self.assertNotEqual(run('linux', PREVIEW_RECIPIENT='age1invalid').returncode, 0)
        self.assertTrue(self.archive.exists())
        self.assertFalse(Path(str(self.archive) + '.age').exists())
        self.assertEqual(run('linux').returncode, 0)
        self.assertEqual(Path(str(self.archive) + '.age').read_text(), 'encrypted age1local')
        self.assertFalse(self.archive.exists())
        image = self.dist / 'freehand-rust-0.1.5-r1.dmg'
        image.write_bytes(b'image')
        sealed = Path(str(image) + '.age')
        self.assertNotEqual(run('signed').returncode, 0)
        self.assertEqual(run('signed', PREVIEW_NOTARY_IDENTITY='local').returncode, 0)
        self.assertFalse(image.exists())
        self.assertEqual(sealed.read_text(), 'encrypted age1intermediate')
        self.assertNotEqual(run('open').returncode, 0)
        self.assertEqual(run('open', PREVIEW_NOTARY_IDENTITY='local').returncode, 0)
        self.assertEqual(image.read_bytes(), b'image')
        self.assertFalse(sealed.exists())
        self.assertEqual(run('macos').returncode, 0)
        self.assertFalse(image.exists())
        self.assertEqual(sealed.read_text(), 'encrypted age1local')

    def test_preview_lists_only_selected_assets_and_never_contacts_github(self):
        self.github()
        image = self.dist / 'freehand-rust-0.1.5-r1.dmg'
        image.write_bytes(b'image')
        (self.dist / 'private.txt').write_text('do not publish')
        result = self.script('github-release.sh', 'preview', 'both')
        self.assertEqual(result.returncode, 0, result.stderr)
        expected = ''.join(f'{hashlib.sha256(p.read_bytes()).hexdigest()}  {p.name}\n' for p in (self.archive, image))
        self.assertEqual((self.dist / 'SHA256SUMS').read_text(), expected)
        self.assertIn(self.archive.name, (self.dist / 'release-notes.md').read_text())
        self.assertFalse(self.log.exists())
        image.unlink()
        self.assertNotEqual(self.script('github-release.sh', 'repository', 'both').returncode, 0)
        self.assertFalse(self.log.exists())

    def test_repository_publishes_verified_draft_for_exact_commit(self):
        self.github()
        subprocess.run(['git', '-c', 'user.name=Test', '-c', 'user.email=test@example.org', 'commit', '-qm',
                        'release', '--allow-empty'], cwd=self.root, check=True)
        sha = subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=self.root, text=True).strip()
        result = self.script('github-release.sh', 'repository', 'linux', MAIN='0' * 40)
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn('release create', self.log.read_text())
        result = self.script('github-release.sh', 'repository', 'linux')
        self.assertEqual(result.returncode, 0, result.stderr)
        log = self.log.read_text()
        self.assertIn(f'--draft --target {sha}', log)
        self.assertIn(f'{self.archive.name} SHA256SUMS', log)
        self.assertIn('--draft=false --latest', log)

    def test_public_distribution_uses_only_downloads_repo_and_stops_on_wrong_digest(self):
        self.github()
        result = self.script('github-release.sh', 'public-downloads', 'linux',
                             FH_DOWNLOADS_REPO='Xanawer/Downloads', CORRUPT='1')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('upload verification failed', result.stderr)
        log = self.log.read_text()
        self.assertIn('release create v0.1.5-r1 -R Xanawer/Downloads --draft --target 0123456789', log)
        self.assertNotIn('Xanawer/FreehandR', log)
        self.assertNotIn('release edit', log)

    def test_public_release_publishes_to_the_separate_host(self):
        self.github()
        result = self.script('github-release.sh', 'public-downloads', 'linux', FH_DOWNLOADS_REPO='Xanawer/Downloads')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('release edit v0.1.5-r1 -R Xanawer/Downloads --draft=false --latest', self.log.read_text())
        self.assertNotIn('Xanawer/FreehandR', self.log.read_text())

    def test_rejects_wrong_destination_and_existing_tag(self):
        self.github()
        for repo, extra in [('Xanawer/FreehandR', {}), ('Other/Downloads', {}),
                            ('Xanawer/Downloads', {'VISIBILITY': 'private'}),
                            ('Xanawer/Downloads', {'REF': 'refs/tags/v0.1.5-r1'})]:
            with self.subTest(repo=repo, extra=extra):
                result = self.script('github-release.sh', 'public-downloads', 'linux', FH_DOWNLOADS_REPO=repo, **extra)
                self.assertNotEqual(result.returncode, 0)
        self.assertNotIn('release create', self.log.read_text())

    def test_cli_archive_contains_executable_and_notices(self):
        self.command('uname', 'case "$1" in -s) echo Linux ;; -m) echo x86_64 ;; esac')
        self.command('cargo', '[[ "$*" == "build --locked --release --no-default-features" ]]')
        binary = self.root / 'target/release/freehand'
        binary.parent.mkdir(parents=True)
        binary.write_text('#!/bin/sh\necho freehand 0.1.5-r1\n')
        for name in ['LICENSE', 'THIRD_PARTY_NOTICES.md', 'assets/licenses/syntax.txt']:
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text('notice')
        result = self.script('package-cli.sh')
        self.assertEqual(result.returncode, 0, result.stderr)
        with tarfile.open(self.archive) as tar:
            prefix = self.archive.name[:-7] + '/'
            self.assertTrue(tar.getmember(prefix + 'freehandr').mode & 0o111)
            for name in ['LICENSE', 'THIRD_PARTY_NOTICES.md', 'syntax.txt']:
                self.assertEqual(tar.extractfile(prefix + name).read(), b'notice')

    @unittest.skipUnless(shutil.which('ruby', path='/usr/bin:/bin'), 'the Homebrew cask check requires Ruby')
    def test_tap_points_to_the_host_that_serves_the_verified_image(self):
        self.command('curl', '''
while [[ "$1" != -o ]]; do shift; done
echo "$3" >> "$LOG"
if [[ "$3" == */SHA256SUMS ]]; then
    printf image | shasum -a 256 | sed 's/  -$/  freehand-rust-0.1.5-r1.dmg/' > "$2"
else
    printf image > "$2"
fi''')
        tap = self.root / 'tap'
        subprocess.run(['git', 'init', '-q', str(tap)], check=True)
        identity = dict(GIT_AUTHOR_NAME='Test', GIT_AUTHOR_EMAIL='test@example.org',
                        GIT_COMMITTER_NAME='Test', GIT_COMMITTER_EMAIL='test@example.org')
        result = self.script('update-tap.sh', '--no-push', FH_TAP_DIR=str(tap),
                             FH_DOWNLOADS_REPO='Xanawer/Downloads', **identity)
        self.assertEqual(result.returncode, 0, result.stderr)
        cask = (tap / 'Casks/freehand-rust.rb').read_text()
        self.assertIn('github.com/Xanawer/Downloads/releases/download/v#{version}', cask)
        self.assertIn('github.com/Xanawer/Downloads/releases/download/v0.1.5-r1/', self.log.read_text())
        self.assertIn(hashlib.sha256(b'image').hexdigest(), cask)
        self.assertNotIn('xattr', cask)

    def test_promote_only_exact_public_preview_after_validation_and_explicit_publish(self):
        self.github()
        gh = self.scripts / 'gh'
        gh.write_text(gh.read_text().replace('case "$*" in', '''case "$*" in
    api*/actions/runs/42) cat run.json ;;
    api*/actions/runs/42/artifacts) cat artifacts.json ;;
    api*/actions/artifacts/76/zip) cat preview.zip ;;
    api*/actions/variables/FH_DOWNLOADS_REPO) echo '{"value":"Xanawer/Downloads"}' ;;
    api*/commits/main) cat head.json ;;'''))
        subprocess.run(['git', '-c', 'user.name=Test', '-c', 'user.email=test@example.org', 'commit', '-qm',
                        'release', '--allow-empty'], cwd=self.root, check=True)
        sha = subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=self.root, text=True).strip()
        host = 'Xanawer/Downloads'
        run = dict(head_sha=sha, head_branch='main', path='.github/workflows/release.yml', event='workflow_dispatch',
                   conclusion='success', display_title='FreehandR 0.1.5-r1 (public-preview)')
        (self.root / 'head.json').write_text(json.dumps({'sha': sha}))
        (self.root / 'run.json').write_text(json.dumps(run))
        package = self.root / 'preview.zip'
        image = self.dist / 'freehand-rust-0.1.5-r1.dmg'
        image.write_bytes(b'image')
        self.assertEqual(self.script('github-release.sh', 'preview', 'both').returncode, 0)
        with ZipFile(package, 'w') as z:
            for p in (image, self.archive, self.dist / 'SHA256SUMS'):
                z.write(p, p.name)
        artifact = dict(name='preview', expired=False, id=76, digest='sha256:' + hashlib.sha256(package.read_bytes()).hexdigest())
        (self.root / 'artifacts.json').write_text(json.dumps({'artifacts': [artifact]}))
        self.archive.write_bytes(b'unrelated local file')

        def promote(*args):
            return self.script('promote-preview.py', '42', *args, FH_DOWNLOADS_REPO=host)

        result = promote()
        self.assertEqual(result.returncode, 0, result.stderr)
        for change in (dict(head_sha='0' * 40), dict(conclusion='failure'), dict(head_branch='feature'),
                       dict(display_title='FreehandR 0.1.5-r1 (preview)')):
            (self.root / 'run.json').write_text(json.dumps(dict(run, **change)))
            self.assertNotEqual(promote('--publish').returncode, 0)
        (self.root / 'run.json').write_text(json.dumps(run))
        data = package.read_bytes()
        package.write_bytes(data + b'corrupt')
        self.assertIn('ZIP checksum mismatch', promote('--publish').stderr)
        package.write_bytes(data)
        (self.root / 'head.json').write_text(json.dumps({'sha': '0' * 40}))
        self.assertIn('main changed', promote('--publish').stderr)
        self.assertNotIn('release create', self.log.read_text())
        (self.root / 'head.json').write_text(json.dumps({'sha': sha}))
        result = promote('--publish')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('release edit v0.1.5-r1 -R Xanawer/Downloads --draft=false --latest', self.log.read_text())
        self.assertEqual(self.archive.read_bytes(), b'unrelated local file')

    def test_notary_wait_reuses_submission_and_only_staples_after_acceptance(self):
        image = self.dist / 'signed.dmg'
        image.write_bytes(b'signed')
        output = self.root / 'outputs'
        submission = '12345678-1234-1234-1234-123456789abc'
        self.command('codesign', '[[ "$1" == --verify ]]')
        self.command('spctl', 'echo gatekeeper >> "$LOG"')
        self.command('plutil', '''python3 -c 'import json,sys; print(json.load(sys.stdin)[sys.argv[1]])' "$2"''')
        self.command('xcrun', '''echo "$1 $2" >> "$LOG"
case "$1 $2" in
    'notarytool submit') echo '{"id":"12345678-1234-1234-1234-123456789abc"}' ;;
    'notarytool wait') [[ "$3" == 12345678-1234-1234-1234-123456789abc ]]; printf '{"status":"%s"}' "$STATUS" ;;
    'stapler staple'|'stapler validate') ;;
    *) exit 1 ;;
esac''')
        env = dict(APPLE_API_KEY='test.p8', APPLE_API_KEY_ID='key', APPLE_API_ISSUER='issuer')
        result = self.script('notarize.sh', image, 'submit', GITHUB_OUTPUT=str(output), **env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(output.read_text().strip(), 'submission=' + submission)
        for status in ['Invalid', 'In Progress', 'Accepted']:
            result = self.script('notarize.sh', image, 'wait', SUBMISSION_ID=submission, STATUS=status, **env)
            self.assertEqual(result.returncode == 0, status == 'Accepted', result.stderr)
            self.assertEqual('stapler' in self.log.read_text(), status == 'Accepted')
        self.assertEqual(self.log.read_text().splitlines(), ['notarytool submit'] + ['notarytool wait'] * 3 +
                         ['stapler staple', 'stapler validate', 'gatekeeper'])
