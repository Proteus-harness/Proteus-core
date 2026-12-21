"""Real installer publication with synthetic module installers; no Cargo/npm/network."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
INSTALL = ROOT / 'install.sh'


def executable(path, body):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(body)
    path.chmod(0o755)


class InstallStagingTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix='proteus install staging ')
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.commands = self.root / 'commands'
        self.commands.mkdir()
        self.runtime = self.root / 'runtime'
        old = self.runtime / 'releases/previous'
        old.mkdir(parents=True)
        (old / 'sentinel').write_text('previous release')
        (self.runtime / 'current').symlink_to('releases/previous')
        self.target = self.root / 'target'
        executable(self.target / 'release/proteus', '#!/bin/sh\nexit 0\n')
        executable(self.commands / 'cargo', """#!/usr/bin/env python3
import json,os,sys
from pathlib import Path
def arg(key): return sys.argv[sys.argv.index(key)+1]
root = Path(arg('--manifest-path')).parent
output = Path(arg('--target-dir')) / os.environ.get('FIXTURE_OUTPUT', 'release/proteus')
assert arg('-p') == 'proteus-core' and arg('--bin') == 'proteus' and arg('--profile') == 'release'
for _ in range(int(os.environ.get('FIXTURE_OUTPUTS', '1'))):
    print(json.dumps(dict(reason='compiler-artifact', target=dict(name='proteus', kind=['bin']),
        profile=dict(test=False), manifest_path=str(root/'crates/proteus-core/Cargo.toml'),
        executable=str(output))))
print(json.dumps(dict(reason='build-finished', success=True)))
""")
        for name in ('node', 'npm'):
            executable(self.commands / name, '#!/bin/sh\nexit 0\n')
        modules = self.root / 'modules'
        modules.mkdir()
        (modules / 'Cargo.toml').write_text('# synthetic Modules source marker\n')
        (modules / 'package.py').write_text('''import argparse
import os
from pathlib import Path
p=argparse.ArgumentParser()
p.add_argument('--profile')
p.add_argument('--bundle',type=Path)
a=p.parse_args()
if os.environ.get('CHECK_MODULE_TARGET'):
    target = Path(os.environ['CARGO_TARGET_DIR'])
    assert target.is_absolute() and (target / 'release/proteus').is_file(), target
b=a.bundle/'bin'
b.mkdir(parents=True)
f=b/'proteus-model-pack-module'
f.write_text('#!/bin/sh\\nexit 0\\n')
f.chmod(0o755)
''')
        runtime_installer = '''import argparse,json,os
from pathlib import Path
p=argparse.ArgumentParser()
p.add_argument('--prefix',type=Path,required=True)
a=p.parse_args()
name={name!r}
current=Path(os.environ['PROTEUS_HOME'])/'current'
assert current.resolve().name=='previous', 'published before runtime installation'
assert a.prefix.name.startswith('.') and a.prefix.name.endswith('.tmp')
with Path(os.environ['INSTALL_TRACE']).open('a') as trace:
 trace.write(json.dumps({{'name':name,'prefix':str(a.prefix)}})+'\\n')
if os.environ.get('FAIL_RUNTIME')==name:
 raise SystemExit(17)
f=a.prefix/'bin'/('proteus-'+name+'-module')
f.write_text('#!/bin/sh\\nexit 0\\n')
f.chmod(0o755)
worker=a.prefix/'share'/(name+'-runtime')/'worker.mjs'
worker.parent.mkdir(parents=True)
worker.write_text('// staged native worker fixture\\n')
'''
        for name, relative in (('pi', 'tool/pi-tools/install.py'),
                               ('opencode', 'workflow/opencode-runtime/install.py')):
            path = modules / relative
            path.parent.mkdir(parents=True)
            path.write_text(runtime_installer.format(name=name))
        self.trace = self.root / 'install-trace.jsonl'
        self.env = {**os.environ, 'PATH': str(self.commands) + os.pathsep + os.environ['PATH'],
                    'PROTEUS_BIN_DIR': str(self.root / 'bin'), 'PROTEUS_HOME': str(self.runtime),
                    'PROTEUS_CONFIG_HOME': str(self.root / 'config'),
                    'PROTEUS_MODULES_SOURCE': str(modules), 'CARGO_TARGET_DIR': str(self.target),
                    'INSTALL_TRACE': str(self.trace)}
        self.env.pop('FAIL_RUNTIME', None)

    def install(self, installer=None):
        return subprocess.run(['/bin/sh', str(installer or INSTALL)], env=self.env,
                              cwd=self.root, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)

    def test_both_node_workers_are_ready_before_snapshot_publication(self):
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        current = (self.runtime / 'current').resolve()
        self.assertNotEqual(current.name, 'previous')
        for name in ('pi', 'opencode'):
            self.assertTrue(os.access(current / 'bin' / ('proteus-' + name + '-module'), os.X_OK))
            self.assertTrue((current / 'share' / (name + '-runtime') / 'worker.mjs').is_file())
        trace = [json.loads(line) for line in self.trace.read_text().splitlines()]
        self.assertEqual([row['name'] for row in trace], ['pi', 'opencode'])
        self.assertEqual(trace[0]['prefix'], trace[1]['prefix'])
        self.assertFalse(Path(trace[0]['prefix']).exists())

    def test_relative_runtime_home_keeps_bundled_worker_after_cwd_change(self):
        executable(self.target / 'release/proteus',
                   '#!/bin/sh\nset -eu\ncd "$1"\ncommand -v proteus-model-pack-module\nexec proteus-model-pack-module\n')
        installed = self.install()
        self.assertEqual(installed.returncode, 0, installed.stderr)
        workspace = self.root / 'different workspace'
        workspace.mkdir()
        env = {**self.env, 'PROTEUS_HOME': 'runtime', 'PATH': os.defpath}
        run = subprocess.run([str(self.root / 'bin/proteus'), str(workspace)],
                             cwd=self.root, env=env, text=True, capture_output=True)
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertEqual(Path(run.stdout.strip()),
                         (self.runtime / 'current/bin/proteus-model-pack-module').resolve())

    def test_reuses_the_callers_relative_cargo_target_from_modules(self):
        self.env['CARGO_TARGET_DIR'] = 'linked target'
        self.env['CHECK_MODULE_TARGET'] = '1'
        (self.root / self.env['CARGO_TARGET_DIR']).symlink_to(self.target, target_is_directory=True)
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.runtime / 'current/proteus').read_bytes(),
                         (self.target / 'release/proteus').read_bytes())

    def test_target_specific_artifact_wins_over_an_existing_default_output(self):
        self.env['FIXTURE_OUTPUT'] = 'configured triple/release/proteus'
        output = self.target / self.env['FIXTURE_OUTPUT']
        executable(output, '#!/bin/sh\necho configured\n')
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.runtime / 'current/proteus').read_bytes(), output.read_bytes())

    def test_missing_or_duplicate_output_stops_before_staging(self):
        for count in ('0', '2'):
            with self.subTest(count=count):
                self.env['FIXTURE_OUTPUTS'] = count
                result = self.install()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn('one existing proteus executable', result.stderr)
                self.assertFalse(self.trace.exists())
                self.assertEqual((self.runtime / 'current').resolve().name, 'previous')

    def test_node_install_failure_preserves_previous_release_and_removes_stage(self):
        self.env['FAIL_RUNTIME'] = 'opencode'
        result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((self.runtime / 'current').resolve().name, 'previous')
        self.assertEqual((self.runtime / 'current/sentinel').read_text(), 'previous release')
        self.assertEqual([path.name for path in (self.runtime / 'releases').iterdir()], ['previous'])
        self.assertFalse((self.root / 'bin/proteus').exists())
        trace = [json.loads(line) for line in self.trace.read_text().splitlines()]
        self.assertEqual([row['name'] for row in trace], ['pi', 'opencode'])

    def test_missing_stock_inputs_stop_publication_but_user_owned_files_need_no_seed(self):
        checkout = self.root / 'partial checkout'
        shutil.copytree(ROOT / 'configs', checkout / 'configs')
        shutil.copy(INSTALL, checkout)
        (checkout / 'scripts').symlink_to(ROOT / 'scripts', target_is_directory=True)
        installer = checkout / 'install.sh'
        source = checkout / 'configs/prompts/direct-patch.md'
        source.unlink()
        result = self.install(installer)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(str(source), result.stderr)
        self.assertFalse(self.trace.exists())
        self.assertEqual((self.runtime / 'current').resolve().name, 'previous')
        self.assertFalse((self.root / 'bin/proteus').exists())

        shutil.copy(ROOT / 'configs/prompts/direct-patch.md', source)
        (checkout / 'configs/pi.config.toml').unlink()
        shutil.rmtree(checkout / 'configs/skills/interactive-response')
        profile = self.root / 'config/configs/pi.config.toml'
        skill = self.runtime / 'skills/interactive-response/SKILL.md'
        for path in (profile, skill):
            path.parent.mkdir(parents=True)
            path.write_text('user owned')
        result = self.install(installer)
        self.assertEqual(result.returncode, 0, result.stderr)
        for path in (profile, skill):
            self.assertEqual(path.read_text(), 'user owned')

    def test_named_profile_created_during_install_is_not_overwritten(self):
        profile = self.root / 'config/configs/pi.config.toml'
        self.env['RACED_PROFILE'] = str(profile)
        self.env['REAL_CP'] = shutil.which('cp')
        executable(self.commands / 'cp', '''#!/bin/sh
set -eu
case "$1" in
    */configs/pi.config.toml) printf '%s\\n' 'user-created profile' > "$RACED_PROFILE" ;;
esac
exec "$REAL_CP" "$@"
''')
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(profile.read_text(), 'user-created profile\n')
        self.assertEqual(list(profile.parent.glob('.proteus-profile.*')), [])

    def test_interrupted_profile_copy_leaves_no_partial_final_file(self):
        profile = self.root / 'config/configs/pi.config.toml'
        self.env['REAL_CP'] = shutil.which('cp')
        executable(self.commands / 'cp', '''#!/bin/sh
set -eu
case "$1" in
    */configs/pi.config.toml) printf '%s\\n' 'partial bytes' > "$2"; exit 42 ;;
esac
exec "$REAL_CP" "$@"
''')
        result = self.install()
        self.assertEqual(result.returncode, 42, result.stderr)
        self.assertFalse(profile.exists())
        self.assertEqual((self.runtime / "current").resolve().name, "previous")
        self.assertEqual([path.name for path in (self.runtime / "releases").iterdir()], ["previous"])
        self.assertEqual(list(profile.parent.glob('.proteus-profile.*')), [])

    def test_default_config_home_preserves_existing_named_profiles(self):
        self.env.pop('PROTEUS_CONFIG_HOME')
        home = self.root / 'home'
        self.env['HOME'] = str(home)
        configs = home / '.config/Proteus-harness/configs'
        configs.mkdir(parents=True)
        profile = configs / 'codex.config.toml'
        profile.write_text('# retained user configuration\n')
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(profile.read_text(), '# retained user configuration\n')
        self.assertTrue((configs / 'config.toml').is_file())
        self.assertTrue((configs / 'fragments/openai-chatgpt.toml').is_file())
        self.assertTrue((configs / 'fixtures/restricted.toml').is_file())
        for name in ('code-mode', 'extended-subscription', 'context-search-chatgpt', 'restricted'):
            self.assertFalse((configs / (name + '.config.toml')).exists(), name)
        self.assertFalse((home / '.config/Proteus-agent').exists())

    def test_launcher_directory_conflict_does_not_activate_release(self):
        for launcher in ('proteus', 'proteus-model-pack-module'):
            for linked in (False, True):
                with self.subTest(launcher=launcher, linked=linked):
                    bin_dir = self.root / f'bin-{launcher}-{linked}'
                    bin_dir.mkdir()
                    self.env['PROTEUS_BIN_DIR'] = str(bin_dir)
                    slot = bin_dir / launcher
                    directory = self.root / f'existing-dir-{launcher}' if linked else slot
                    directory.mkdir()
                    if linked:
                        slot.symlink_to(directory, target_is_directory=True)
                    result = self.install()
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn('Cannot install launcher over directory', result.stderr)
                    self.assertFalse(self.trace.exists())
                    self.assertEqual((self.runtime / 'current').resolve().name, 'previous')
                    self.assertEqual(list(directory.iterdir()), [])
                    self.assertEqual(slot.is_symlink(), linked)

    def test_missing_node_prerequisite_fails_before_build_or_staging(self):
        for missing in ('node', 'npm'):
            with self.subTest(missing=missing):
                commands = self.root / ('prerequisites-' + missing)
                commands.mkdir()
                (commands / 'dirname').symlink_to(shutil.which('dirname'))
                if missing == 'npm':
                    executable(commands / 'node', '#!/bin/sh\nexit 0\n')
                self.env['PATH'] = str(commands)
                result = self.install()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("required command '" + missing + "' not found", result.stderr)
                self.assertFalse(self.trace.exists())
                self.assertEqual((self.runtime / 'current').resolve().name, 'previous')
                self.assertEqual([path.name for path in (self.runtime / 'releases').iterdir()], ['previous'])


if __name__ == '__main__':
    unittest.main()
