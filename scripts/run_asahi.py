"""Let GPUI consider Apple's Linux Vulkan driver until it honors wgpu flags upstream."""

import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


def renderer_override():
    metadata = json.loads(subprocess.check_output([
        'cargo', 'metadata', '--locked', '--format-version', '1',
        '--filter-platform', 'aarch64-unknown-linux-gnu',
    ]))
    renderer = next(p for p in metadata['packages'] if p['name'] == 'gpui-fast-wgpu')
    source = Path(renderer['manifest_path']).parent
    revision = renderer['source'].split('#')[-1]
    target = Path(metadata['target_directory']) / f'asahi-wgpu-{revision}'
    if target.exists():
        return target

    target.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=target.parent) as tmp:
        crate = Path(tmp) / 'renderer'
        shutil.copytree(source, crate)
        # Resolve the sibling through the project's existing crates.io patch instead.
        manifest = crate / 'Cargo.toml'
        manifest.write_text(manifest.read_text().replace('path = "../gpui"\n', ''))
        context = crate / 'src/wgpu_context.rs'
        original = context.read_text()
        marker = 'wgpu::Instance::new(wgpu::InstanceDescriptor {\n            backends,\n            flags: wgpu::InstanceFlags::default(),'
        if original.count(marker) != 1:
            sys.exit('GPUI instance setup changed; review the Asahi override in scripts/run_asahi.py')
        context.write_text(original.replace(marker, marker.replace('default()', 'from_env_or_default()')))
        crate.rename(target)
    return target


if __name__ == '__main__':
    os.environ.setdefault('WGPU_ALLOW_UNDERLYING_NONCOMPLIANT_ADAPTER', '1')
    paths = json.dumps([str(renderer_override())])
    os.execvp('cargo', ['cargo', '--config', f'paths={paths}', 'run', '--locked', '--release', '--', *sys.argv[1:]])
