"""Hermetic CMake contract tests, driven by `crates/hapx/tests/native_template.rs`.

Requires CMake and a host C compiler, but no HarmonyOS SDK or Rust downloads.
The Cargo target locates both and fails with a locating message when one is
missing; this script itself never skips.
"""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

# `.../crates/hapx/tests/templates/native_rust_template.py`: four levels up is
# the repository root.
TEMPLATE = (Path(__file__).resolve().parents[4] / 'crates/hapx/assets/templates'
            / 'application-native-rust')
TARGETS = {
    'arm64-v8a': 'aarch64-unknown-linux-ohos',
    'x86_64': 'x86_64-unknown-linux-ohos',
    'armeabi-v7a': 'armv7-unknown-linux-ohos',
}


class NativeRustTemplate(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix='hapx rust template ')
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.project = self.root / 'project with spaces'
        shutil.copytree(TEMPLATE, self.project)
        self.source = self.project / 'entry/src/main/rs'
        self.sdk = self.root / 'fake sdk'
        (self.sdk / 'llvm/bin').mkdir(parents=True)
        for target in TARGETS.values():
            (self.sdk / 'llvm/bin' / (target + '-clang')).touch()
        cargo_script = '''
import json, os, pathlib, sys
args = sys.argv[1:]
metadata_file = pathlib.Path('metadata.json')
metadata = json.loads(metadata_file.read_text())
if args[0] == 'metadata':
    if pathlib.Path('fail-metadata').exists():
        print('invalid manifest fixture', file=sys.stderr)
        sys.exit(19)
    print(json.dumps(metadata))
    sys.exit(0)
lib_name = next(t['name'] for t in metadata['packages'][0]['targets'] if 'cdylib' in t['kind'])
target = args[args.index('--target') + 1]
profile = args[args.index('--profile') + 1]
output = pathlib.Path(os.environ['CARGO_TARGET_DIR'])
output.mkdir(parents=True, exist_ok=True)
with (output / 'calls.jsonl').open('a') as record:
    record.write(json.dumps({'args': args, 'env': dict(os.environ)}) + '\\n')
if pathlib.Path('fail-build').exists():
    sys.exit(17)
library = output / target / ('debug' if profile == 'dev' else 'release') / ('lib' + lib_name + '.so')
library.parent.mkdir(parents=True, exist_ok=True)
library.write_text(profile)
'''
        if os.name == 'nt':
            script = self.root / 'recording cargo.py'
            script.write_text(cargo_script)
            launcher = self.root / 'recording cargo.rs'
            launcher.write_text(
                'use std::process::{exit, Command};\n'
                'fn main() {\n'
                f'    let status = Command::new({json.dumps(sys.executable)})\n'
                f'        .arg({json.dumps(str(script))})\n'
                '        .args(std::env::args_os().skip(1))\n'
                '        .status()\n'
                '        .expect("launch recording cargo");\n'
                '    exit(status.code().unwrap_or(1));\n'
                '}\n'
            )
            self.cargo = self.root / 'recording cargo.exe'
            compiled = subprocess.run(
                [os.environ.get('RUSTC', 'rustc'), '--edition=2021',
                 '--crate-name', 'recording_cargo',
                 str(launcher), '-o', str(self.cargo)],
                capture_output=True, text=True)
            self.assertEqual(compiled.returncode, 0,
                             compiled.stdout + compiled.stderr)
        else:
            self.cargo = self.root / 'recording cargo'
            self.cargo.write_text('#!' + sys.executable + '\n' + cargo_script)
            self.cargo.chmod(0o755)
        self.build = self.root / 'build with spaces'
        self.set_metadata()

    def set_metadata(self, name='entry', kind='cdylib'):
        metadata = {'packages': [
            {'manifest_path': str(self.source / 'Cargo.toml'),
             'targets': [{'name': name, 'kind': [kind]},
                         {'name': 'build-script-build', 'kind': ['custom-build']},
                         {'name': 'example', 'kind': ['example']}]}]}
        (self.source / 'metadata.json').write_text(json.dumps(metadata))

    def test_library_name_comes_from_cargo_and_updates_after_manifest_change(self):
        self.configure()
        self.set_metadata(name='custom_native')
        manifest = self.source / 'Cargo.toml'
        manifest.write_text(manifest.read_text().replace('name = "entry"', 'name = "custom_native"'))
        self.run_cmake('--build', self.build)
        staged = self.project / 'entry/libs/arm64-v8a'
        self.assertEqual((staged / 'libcustom_native.so').read_text(), 'dev')
        self.assertFalse((staged / 'libentry.so').exists())
        self.run_cmake('--build', self.build, '--target', 'clean')
        self.assertFalse((staged / 'libcustom_native.so').exists())

    def test_rejects_multiple_packages(self):
        path = self.source / 'metadata.json'
        metadata = json.loads(path.read_text())
        metadata['packages'].append(metadata['packages'][0])
        path.write_text(json.dumps(metadata))
        self.assertIn('Expected one standalone Cargo package', self.configure(succeeds=False))

    def test_rejects_missing_cdylib(self):
        self.set_metadata(kind='rlib')
        self.assertIn('must define a cdylib', self.configure(succeeds=False))

    def test_empty_targets_report_missing_cdylib(self):
        path = self.source / 'metadata.json'
        metadata = json.loads(path.read_text())
        metadata['packages'][0]['targets'] = []
        path.write_text(json.dumps(metadata))
        self.assertIn('must define a cdylib', self.configure(succeeds=False))

    def test_skips_non_library_targets_before_cdylib(self):
        path = self.source / 'metadata.json'
        metadata = json.loads(path.read_text())
        metadata['packages'][0]['targets'].insert(0, {'name': 'example', 'kind': ['example']})
        path.write_text(json.dumps(metadata))
        self.configure()
        self.run_cmake('--build', self.build)
        self.assertTrue((self.project / 'entry/libs/arm64-v8a/libentry.so').is_file())

    def test_metadata_failure_is_reported(self):
        (self.source / 'fail-metadata').touch()
        self.assertIn('invalid manifest fixture', self.configure(succeeds=False))

    def run_cmake(self, *args, succeeds=True):
        result = subprocess.run(['cmake', *map(str, args)], capture_output=True, text=True)
        if succeeds:
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        else:
            self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        return result.stdout + result.stderr

    def configure(self, abi='arm64-v8a', mode='Debug', succeeds=True):
        return self.run_cmake('-S', self.source, '-B', self.build,
                              '-DCMAKE_POLICY_VERSION_MINIMUM=3.5',
                              '-DOHOS_SDK_NATIVE=' + str(self.sdk),
                              '-DOHOS_ARCH=' + abi, '-DCMAKE_BUILD_TYPE=' + mode,
                              '-DCARGO_EXECUTABLE=' + str(self.cargo), succeeds=succeeds)

    def test_profiles_abis_incremental_build_and_clean(self):
        for abi, target in TARGETS.items():
            for mode in ('Debug', 'Release', 'RelWithDebInfo'):
                with self.subTest(abi=abi, mode=mode):
                    self.build = self.root / (abi + ' ' + mode)
                    self.configure(abi, mode)
                    self.run_cmake('--build', self.build)
                    staged = self.project / 'entry/libs' / abi / 'libentry.so'
                    profile = 'dev' if mode == 'Debug' else 'release'
                    self.assertEqual(staged.read_text(), profile)
                    record = self.build / 'rust/calls.jsonl'
                    call = json.loads(record.read_text().splitlines()[0])
                    self.assertEqual(call['env']['OHOS_NDK_HOME'], str(self.sdk))
                    self.assertEqual(call['env']['CARGO_TARGET_' + target.upper().replace('-', '_') + '_LINKER'],
                                     str(self.sdk / 'llvm/bin' / (target + '-clang')))
                    self.assertEqual(call['args'][call['args'].index('--manifest-path') + 1],
                                     str(self.source / 'Cargo.toml'))
                    self.run_cmake('--build', self.build)
                    self.assertEqual(len(record.read_text().splitlines()), 2)
                    unrelated = staged.with_name('libuser.so')
                    unrelated.write_text('user library')
                    self.run_cmake('--build', self.build, '--target', 'clean')
                    self.assertEqual(unrelated.read_text(), 'user library')
                    self.assertFalse(staged.exists())
                    self.assertFalse(list((self.build / 'rust').glob('**/libentry.so')))
                    self.assertTrue((self.source / 'lib.rs').is_file())

    def test_rejects_unknown_abi(self):
        self.assertIn('unsupported OHOS_ARCH', self.configure(abi='mips', succeeds=False))

    def test_rejects_missing_linker(self):
        (self.sdk / 'llvm/bin/aarch64-unknown-linux-ohos-clang').unlink()
        self.assertIn('Rust linker not found', self.configure(succeeds=False))

    def test_rejects_missing_sdk(self):
        output = self.run_cmake('-S', self.source, '-B', self.build, succeeds=False)
        self.assertIn('OHOS_SDK_NATIVE', output)

    def test_rejects_missing_cargo(self):
        self.configure()
        output = self.run_cmake('-S', self.source, '-B', self.build,
                                '-DCARGO_EXECUTABLE=', succeeds=False)
        self.assertIn('Cargo not found', output)

    def test_cargo_failure_stops_staging(self):
        self.configure()
        (self.source / 'fail-build').touch()
        self.run_cmake('--build', self.build, succeeds=False)
        self.assertFalse((self.project / 'entry/libs/arm64-v8a/libentry.so').exists())


if __name__ == '__main__':
    unittest.main()
