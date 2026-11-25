#!/usr/bin/env python3
"""Real browser -> loopback TCP -> exact firmware Rust parser/router -> 0600 PCM snapshot.

No route.fulfill or fake JSON API. A test-only Rust adapter is compiled into
an isolated COPY of firmware sources. Historical mode exercises the
router directly; production-listener mode uses the actual WebServer on loopback. The only backend changes in this copy are:
  * dynamic HEAD dashboard static asset pin (original assets.rs route semantics),
  * a test-only setup binding 127.0.0.1, with either the historical router
    bridge or the actual production WebServer bind/run methods.
Never publishes backend listener changes or writes to firmware source tree.

`--prepare` populates the ignored staging crate for an offline Cargo build.
`--run` launches the compiled test server and real Chromium page assertions;
requires previously successful `cargo test --no-run` in the staged crate.
"""
from __future__ import annotations
import argparse
from contextlib import contextmanager
from datetime import datetime, timedelta, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import select
import shutil
import signal
import socket
import subprocess
import tempfile
import tarfile
import time
import urllib.error
import urllib.request

DASHBOARD = Path(__file__).resolve().parent
ROOT = DASHBOARD.parents[1]
FIRMWARE_DEFAULT = Path('/data/workspace/v851se-integration-20261121-reviewed')
STAGE = ROOT / 'target/host-backend-e2e'
SHIM = DASHBOARD / 'fixtures/firmware-loopback-server.rs'
PRODUCTION_SHIM = DASHBOARD / 'fixtures/firmware-production-listener.rs'
API = '/api/v1/diagnostics/audio/pipeline'


def firmware_crate(repository: Path) -> Path:
    return repository / 'meta-carlinkit/recipes-bsp/carlinkit-otalib'


def source_head(repo: Path) -> str:
    return subprocess.check_output(['git', '-C', str(repo), 'rev-parse', 'HEAD'], text=True).strip()


def sha256(payload: bytes) -> str:
    return hashlib.sha256(payload).hexdigest()


def archive_crate(repo: Path, revision: str, target: Path) -> str:
    # Resolve once; never copy an independently owned mutable worktree.
    commit = subprocess.check_output(
        ['git', '-C', str(repo), 'rev-parse', '--verify', '--end-of-options', revision + '^{commit}'],
        text=True).strip()
    subtree = 'meta-carlinkit/recipes-bsp/carlinkit-otalib'
    with tempfile.TemporaryFile() as archive:
        subprocess.run(['git', '-C', str(repo), 'archive', '--format=tar',
                        f'{commit}:{subtree}'], stdout=archive, check=True)
        archive.seek(0)
        with tarfile.open(fileobj=archive) as tar:
            tar.extractall(target, filter='data')
    return commit


def tree_digest(root: Path) -> str:
    # Include every staged file (not just the three router modules).
    digest = hashlib.sha256()
    for path in sorted(root.rglob('*')):
        assert not path.is_symlink(), f'unexpected staged symlink: {path}'
        if path.is_file():
            relative = path.relative_to(root).as_posix().encode()
            digest.update(relative + b'\0' + hashlib.sha256(path.read_bytes()).digest())
    return digest.hexdigest()


def verify_staged(crate: Path, evidence: dict) -> None:
    assert tree_digest(crate) == evidence['staged_crate_sha256'], (
        'staged crate changed: prepare and compile again')


BASELINE_MANIFEST = 'd11d4a9b185f0ff2a150b974faeb632577a33579dc479f718827145663e99a70'


def verify_assets(assets: Path, expected_manifest: str | None = None) -> str:
    payload = (assets / 'asset-manifest.json').read_bytes()
    if expected_manifest is not None:
        assert re.fullmatch(r'[0-9a-f]{64}', expected_manifest), 'expected SHA-256 required'
        assert sha256(payload) == expected_manifest, 'embedded manifest differs from expected release pin'
    manifest = json.loads(payload)
    assert manifest['version'] == 1 and len(manifest['assets']) == 2
    assert '/admin.html' in manifest['assets']
    js_assets = [path for path in manifest['assets'] if re.fullmatch(r'/assets/admin-[A-Za-z0-9_-]+\.js', path)]
    assert len(js_assets) == 1
    for path, variants in manifest['assets'].items():
        for key, extension in [('identity', ''), ('br', '.br'), ('gzip', '.gz')]:
            file = assets / (path[1:] + extension)
            data = file.read_bytes()
            assert len(data) == variants[key]['size'] and sha256(data) == variants[key]['sha256']
    return Path(js_assets[0]).name


def prepare(repo: Path, revision: str = 'HEAD', production_listener: bool = False,
            embedded_manifest: str | None = None, legacy_baseline: bool = False) -> None:
    assert not embedded_manifest or production_listener, 'embedded release test requires actual listener'
    assert not legacy_baseline or embedded_manifest == BASELINE_MANIFEST, 'legacy baseline exception is limited to the known older manifest'
    shim = PRODUCTION_SHIM if production_listener else SHIM
    assert shim.is_file()
    STAGE.mkdir(parents=True, exist_ok=True)
    (STAGE / 'source-evidence.json').unlink(missing_ok=True)
    target = STAGE / 'crate'
    if target.exists():
        shutil.rmtree(target)
    commit = archive_crate(repo, revision, target)
    assert (target / 'Cargo.lock').is_file() and (target / 'src/web/mod.rs').is_file()
    target_assets = target / 'src/web/assets'
    assets = target_assets if embedded_manifest else DASHBOARD / 'dist'
    new_js = verify_assets(assets, embedded_manifest)
    source_hashes = {
        'firmware_router_sha256': sha256((target / 'src/web/mod.rs').read_bytes()),
        'firmware_deep_router_sha256': sha256((target / 'src/web/tools/deep.rs').read_bytes()),
        'firmware_tools_sha256': sha256((target / 'src/web/tools.rs').read_bytes()),
        'firmware_original_static_manifest_sha256': sha256((target_assets / 'asset-manifest.json').read_bytes()),
        'firmware_original_selector_sha256': sha256((target / 'src/web/assets.rs').read_bytes()),
    }
    # The staging checkout is nested under CatPlay's unrelated Cargo workspace;
    # make this COPY an independent workspace without touching either owner.
    (target / 'Cargo.toml').write_text((target / 'Cargo.toml').read_text() + '\n[workspace]\n')
    original = (target / 'src/web/assets.rs').read_text()
    old_names = set(re.findall(r'include_bytes!\("assets/assets/(admin-[A-Za-z0-9_-]+\.js)', original))
    assert len(old_names) == 1
    old_js = next(iter(old_names))
    if embedded_manifest:
        assert old_js == new_js, 'embedded selector does not match its manifest'
        # No writes to the production asset selector or embedded files.
    else:
        patched = original.replace(old_js, new_js)
        if old_js != new_js:
            assert patched != original
        (target / 'src/web/assets.rs').write_text(patched)
        shutil.rmtree(target_assets)
        shutil.copytree(assets, target_assets)
    # No firmware router source copied into the resulting test shim; it is
    # compiled from unchanged real backend route logic under src/web/mod.rs.
    source = target / 'src/web/mod.rs'
    assert 'mod host_e2e;' not in source.read_text()
    source.write_text(source.read_text() + '\n#[cfg(test)]\nmod host_e2e;\n')
    shutil.copy2(shim, target / 'src/web/host_e2e.rs')
    evidence = {
        'dashboard_git_sha': source_head(ROOT),
        'firmware_git_sha': commit,
        **source_hashes,
        'source_static_manifest_sha256': sha256((assets / 'asset-manifest.json').read_bytes()),
        'firmware_source_js': old_js,
        'current_dashboard_js': new_js,
        'firmware_pin_is_current': source_hashes['firmware_original_static_manifest_sha256'] == sha256((assets / 'asset-manifest.json').read_bytes()),
        'staged_crate_sha256': tree_digest(target),
        'test_only': True,
        'production_listener': production_listener,
        'embedded_manifest': embedded_manifest,
        'legacy_baseline': legacy_baseline,
    }
    (STAGE / 'source-evidence.json').write_text(json.dumps(evidence, indent=2) + '\n')
    print('PREPARED isolated backend with embedded assets' if embedded_manifest else 'PREPARED isolated backend source overlay', target, flush=True)
    print(json.dumps(evidence, indent=2), flush=True)


def ready_port(output: bytes) -> int | None:
    match = re.search(rb'CATPLAY_E2E_READY 127\.0\.0\.1:([0-9]{1,5})\r?\n', output)
    if match:
        port = int(match.group(1))
        if 1024 <= port <= 65535:
            return port
    return None


@contextmanager
def server(crate: Path, directory: Path, enabled: bool):
    env = dict(os.environ,
               CATPLAY_E2E_PRIVATE_DIR=str(directory),
               CATPLAY_E2E_CONTEXT='enabled' if enabled else 'disabled')
    # Run only the test-only loopback adapter. No binary is installed or daemonized.
    cmd = ['cargo', 'test', '--offline', '--locked', '--lib',
           'web::host_e2e::serve_loopback_until_terminated', '--', '--ignored', '--nocapture', '--test-threads=1']
    proc = subprocess.Popen(cmd, cwd=crate, env=env, stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT, start_new_session=True)
    output = b''
    try:
        deadline = time.monotonic() + 45
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                raise RuntimeError(f'backend terminated: {output[-5000:]!r}')
            readable, _, _ = select.select([proc.stdout], [], [], 0.3)
            if not readable:
                continue
            chunk = os.read(proc.stdout.fileno(), 4096)
            if not chunk:
                raise RuntimeError(f'backend closed stdout: {output[-5000:]!r}')
            output = (output + chunk)[-65536:]
            port = ready_port(output)
            if port is not None:
                break
        else:
            raise RuntimeError(f'backend never bound localhost TCP: {output[-3500:]!r}')
        yield f'http://127.0.0.1:{port}'
    finally:
        if proc.poll() is None:
            os.killpg(proc.pid, signal.SIGTERM)
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                os.killpg(proc.pid, signal.SIGKILL)
                proc.wait(timeout=5)
        if proc.stdout:
            proc.stdout.close()


def http(base: str, path: str = API, method: str = 'GET', extra: dict | None = None):
    req = urllib.request.Request(base + path, method=method,
                                 headers={'Accept-Encoding': 'identity', **(extra or {})})
    try:
        with urllib.request.urlopen(req, timeout=3) as response:
            return response.status, response.headers, response.read()
    except urllib.error.HTTPError as exc:
        return exc.code, exc.headers, exc.read()


def stamp(seconds_ago: int = 0) -> str:
    return (datetime.now(timezone.utc) - timedelta(seconds=seconds_ago)).isoformat(timespec='seconds').replace('+00:00', 'Z')


def sample(seconds_ago=0):
    return dict(schema_version=1, sampled_at=stamp(seconds_ago),sample_rate_hz=48000,channels=2,
                source_queued_ms=61,output_queued_ms=42,source_capacity_ms=171,
                output_capacity_ms=42,source_overflow_samples=0,output_overflow_samples=3,
                transferred_timeline_samples=4096,transfer_ready=True)


def write_snapshot(directory: Path, doc: dict, mode: int = 0o600):
    path = directory / 'audio-pipeline-v1.json'
    tmp = directory / 'atomic-write.tmp'
    tmp.write_bytes(json.dumps(doc, separators=(',', ':')).encode())
    os.chmod(tmp, mode)
    tmp.replace(path)
    return path


def other_deep_sources(directory: Path):
    """Offline test-only source data; absent live producers stay unknown."""
    t = stamp()
    documents = {
        'audio-v1.json': dict(schema_version=1,sampled_at=t,stream='active',
            output_route='headunit',input_route='unknown',sample_rate_hz=48000,
            channels=2,buffer_ms=None,underruns=None,overruns=None,ducking='unknown'),
        'usb-v1.json': dict(schema_version=1,sampled_at=t,role='unknown',
            enumeration='configured',speed='high',vbus_present=None,
            advertised_ma=None,resets=None,disconnects=None,protocol_errors=None,
            last_failure=None),
        'recovery-v1.json': dict(schema_version=1,sampled_at=t,
            boot_medium='unknown',active_slot='unknown',fallback_slot='unknown',
            image_integrity='unknown',recovery_tested='unknown',fallback_available=None,
            last_boot='unknown'),
        'phones-v1.json': dict(schema_version=1,sampled_at=t,session='connected',
            slots=[dict(slot=1,state='connected',priority=None,can_select=False)]),
    }
    for filename, document in documents.items():
        path = directory / filename
        path.write_bytes(json.dumps(document, separators=(',', ':')).encode())
        os.chmod(path, 0o600)
    return documents


def check_backend_deep_routes(base: str, documents: dict):
    paths = {
        'audio-v1.json':'/api/v1/diagnostics/audio',
        'usb-v1.json':'/api/v1/diagnostics/usb',
        'recovery-v1.json':'/api/v1/diagnostics/recovery',
        'phones-v1.json':'/api/v1/phones',
    }
    for filename, path in paths.items():
        code, headers, raw = http(base, path)
        assert code == 200, (path,code,raw)
        parsed = json.loads(raw)
        assert parsed == documents[filename], (path,parsed)
        assert headers.get('Cache-Control') == 'no-store'
        print('PASS real firmware source HTTP GET',path, flush=True)
    code, _, raw = http(base,'/api/v1/diagnostics/health')
    assert code == 200, (code,raw)
    health = json.loads(raw)
    assert health['last_boot_reason'] == 'unknown' and health['soc_temp_mc'] is None
    assert health['uptime_seconds'] >= 0
    assert http(base,'/api/v1/status')[0] == 503, 'without active runtime status must fail closed'
    assert http(base,'/props')[0] == 403, 'admin property listing not authorized'
    assert http(base,'/api/v1/actions')[0] in (503,403), 'no actions without authorization'
    print('PASS real firmware health boot clock 200 and unavailable live status/settings',flush=True)


def real_browser_checks(base: str, directory: Path, firmware_old_js: str, latest_js: str, assets: Path, legacy_baseline: bool = False):
    from playwright.sync_api import sync_playwright
    path = directory / 'audio-pipeline-v1.json'
    try:
        path.unlink()
    except FileNotFoundError:
        pass
    code, headers, body = http(base)
    assert code == 503 and b'unavailable' in body, (code, body)
    print('PASS real HTTP optional route 503 absent', flush=True)
    docs = other_deep_sources(directory)
    check_backend_deep_routes(base, docs)
    new_js = next(path[1:] for path in json.loads((assets/'asset-manifest.json').read_text())['assets'] if path.endswith('.js'))
    js_status, js_headers, js_body = http(base, '/' + new_js)
    assert js_status == 200 and sha256(js_body) == sha256((assets/new_js).read_bytes())
    assert js_headers.get('Cache-Control') == 'public, max-age=31536000, immutable'
    assert js_headers.get('Content-Type', '').startswith('text/javascript')
    br_status, br_headers, br_body = http(base,'/' + new_js, extra={'Accept-Encoding':'br'})
    assert br_status == 200 and br_headers.get('Content-Encoding') == 'br'
    assert sha256(br_body) == sha256((assets/(new_js+'.br')).read_bytes())
    gz_status, gz_headers, gz_body = http(base,'/' + new_js, extra={'Accept-Encoding':'gzip'})
    assert gz_status == 200 and gz_headers.get('Content-Encoding') == 'gzip'
    assert sha256(gz_body) == sha256((assets/(new_js+'.gz')).read_bytes())
    if firmware_old_js != latest_js:
        assert http(base,'/assets/' + firmware_old_js)[0] == 404, 'outdated firmware-pinned asset must not be served by latest test bundle'
    assert http(base,extra={'Host':'evil.example'})[0] == 403
    print('PASS actual firmware static JS identity/Brotli SHA, strict Host, stale asset excluded',flush=True)
    page_requests = []
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch(headless=True, args=['--no-sandbox', '--disable-dev-shm-usage'])
        try:
            for width, height in [(320, 700), (390, 850), (1280, 800)]:
                ctx = browser.new_context(viewport={'width': width, 'height': height}, service_workers='block')
                page = ctx.new_page()
                page_errors = []
                page.on('pageerror', lambda ex: page_errors.append(str(ex)))
                page.on('request', lambda req: page_requests.append((req.method, req.url)))
                page.goto(base + '/admin.html', wait_until='load', timeout=10000)
                page.wait_for_function("() => document.querySelector('#audioPipelineMessage')?.textContent.includes('unavailable')")
                assert page.locator('#audioPipelineQueues .pcm-queue').count() == 0
                assert page.locator('#audioPipelineStats .metric').count() == 0
                assert page.locator('#reloadAudioPipeline').is_visible()
                # Other real source-backed optional routes coexist: no fake
                # health or USB counters, no microphone routing assertion.
                page.wait_for_function("() => document.querySelector('#audioDeepData')?.textContent.includes('Head unit')")
                assert 'Unknown' in page.locator('#audioDeepData').inner_text()
                page.wait_for_function("() => document.querySelector('#usbDeepData')?.textContent.includes('Configured')")
                assert 'Unknown' in page.locator('#usbDeepData').inner_text()
                page.wait_for_function("() => document.querySelector('#healthDeepData')?.textContent.includes('Uptime')")
                assert 'Unknown' in page.locator('#healthDeepData').inner_text()
                page.wait_for_function("() => document.querySelector('#recoveryDeepData')?.textContent.includes('Unknown')")
                # The precise HTML and JS actually came from the compiled assets,
                # delivered by original firmware asset selector/HTTP writer.
                code, headers, body = http(base, '/admin.html')
                assert code == 200 and sha256(body) == sha256((assets/'admin.html').read_bytes())
                assert 'script-src' in headers.get('Content-Security-Policy', '')
                assert headers.get('Cache-Control') == 'no-store'
                write_snapshot(directory, sample())
                code, headers, body = http(base)
                assert code == 200, (code, body)
                assert json.loads(body)['output_queued_ms'] == 42
                assert headers.get('Cache-Control') == 'no-store'
                with page.expect_response(lambda response: response.url.endswith(API) and response.status == 200):
                    page.locator('#reloadAudioPipeline').click()
                page.wait_for_function("() => document.querySelectorAll('#audioPipelineQueues .pcm-queue').length === 2")
                assert '61 / 171 ms' in page.locator('#audioPipelineQueues').inner_text()
                assert '42 / 42 ms' in page.locator('#audioPipelineQueues').inner_text()
                assert '4,096' in page.locator('#audioPipelineStats').inner_text()
                assert 'not speaker latency' in page.locator('#audioPipelineMessage').inner_text()
                assert page.locator('#audioPipelineQueues [role="progressbar"]').count() == 2
                assert page.evaluate('document.documentElement.scrollWidth <= document.documentElement.clientWidth')
                # Real firmware owner/mode gates, deliberately not simulated.
                os.chmod(path, 0o644)
                assert http(base)[0] == 503
                with page.expect_response(lambda r: r.url.endswith(API) and r.status == 503):
                    page.locator('#reloadAudioPipeline').click()
                page.wait_for_function("() => document.querySelectorAll('#audioPipelineQueues .pcm-queue').length === 0")
                assert page.locator('#audioPipelineStats .metric').count() == 0
                write_snapshot(directory, sample(seconds_ago=40))
                assert http(base)[0] == 503, 'event timestamp must expire regardless of fresh file mtime'
                with page.expect_response(lambda r: r.url.endswith(API) and r.status == 503):
                    page.locator('#reloadAudioPipeline').click()
                assert page.locator('#audioPipelineQueues .pcm-queue').count() == 0
                # Stale file timestamps fail even if JSON event date is fresh.
                write_snapshot(directory, sample())
                mtime = time.time() - 120
                os.utime(path, (mtime, mtime))
                assert http(base)[0] == 503, 'expired file mtime must fail'
                # Strict type+size validation on the real firmware route.
                write_snapshot(directory, dict(sample(), raw_pcm=[2, 3]))
                assert http(base)[0] == 503, 'unknown raw media field must fail'
                path.write_bytes(b'{' + b'x'*4200 + b'}')
                assert http(base)[0] == 503, 'oversized source must fail'
                write_snapshot(directory, sample())
                os.chmod(directory, 0o755)
                try:
                    assert http(base)[0] == 503, 'private directory must remain 0700'
                finally:
                    os.chmod(directory, 0o700)
                path.unlink()
                bad_target = directory / 'alternate.json'
                bad_target.write_text(json.dumps(sample()))
                os.chmod(bad_target, 0o600)
                path.symlink_to(bad_target)
                assert http(base)[0] == 503, 'symlink source must fail closed'
                path.unlink()
                bad_target.unlink()
                assert http(base, extra={'Origin': 'http://evil.example'})[0] == 403
                assert http(base, method='POST')[0] == 405
                write_snapshot(directory, sample())
                with page.expect_response(lambda r: r.url.endswith(API) and r.status == 200):
                    page.locator('#reloadAudioPipeline').click()
                page.wait_for_function("() => document.querySelectorAll('#audioPipelineQueues .pcm-queue').length === 2")
                if width == 390 and not legacy_baseline:
                    # Near-expiry observation must disappear on its own even
                    # with the backend still present; no additional PCM GET.
                    write_snapshot(directory, sample(seconds_ago=7))
                    with page.expect_response(lambda r: r.url.endswith(API) and r.status == 200):
                        page.locator('#reloadAudioPipeline').click()
                    page.wait_for_function("() => document.querySelector('#audioPipelineMessage')?.textContent.includes('observation at')")
                    count = sum(url.endswith(API) for _, url in page_requests)
                    page.wait_for_function("() => document.querySelector('#audioPipelineMessage')?.textContent.includes('expired')", timeout=6000)
                    assert page.locator('#audioPipelineQueues .pcm-queue').count() == 0
                    assert page.locator('#audioPipelineStats .metric').count() == 0
                    assert sum(url.endswith(API) for _, url in page_requests) == count
                    print('PASS visible PCM observation expires without further GETs', flush=True)
                assert not page_errors, page_errors
                print(f'PASS real Chromium+firmware TCP {width}x{height}: 200/503/403/405, UI clears/recovers, 0600, stale event, symlink', flush=True)
                ctx.close()
                path.unlink()
        finally:
            browser.close()
    assert any(url.endswith(API) for _, url in page_requests)
    assert all(url.startswith(base + '/') for _, url in page_requests),page_requests
    assert all(method == 'GET' for method, url in page_requests if url.endswith(API))
    print(f'PASS browser made {len(page_requests)} actual same-origin HTTP requests; ZERO intercepted responses', flush=True)


def check_production_boundary(base: str) -> None:
    port = int(base.rsplit(':', 1)[1])
    # Actual alternate loopback peer (not the admitted 127.0.0.1 address).
    with socket.create_connection(('127.0.0.1', port), timeout=3,
                                  source_address=('127.0.0.2', 0)) as connection:
        connection.sendall(f'GET {API} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n'.encode())
        response = connection.makefile('rb')
        with response:
            assert response.readline().startswith(b'HTTP/1.1 403')
    for path in ['/api/v1/phones/identifiers', '/api/v1/phones/select',
                 '/api/v1/actions/reboot-dongle']:
        assert http(base, path, method='POST')[0] == 403, path
    assert http(base, '/api/v1/actions')[0] == 503
    assert http(base, '/props')[0] == 403
    assert http(base, extra={'Origin': base.replace('http:', 'https:')})[0] == 403
    print('PASS real WebServer peer, origin and read-only action boundaries', flush=True)


def run() -> None:
    evidence = json.loads((STAGE / 'source-evidence.json').read_text())
    crate = STAGE / 'crate'
    assets = crate / 'src/web/assets'
    verify_assets(assets, evidence['source_static_manifest_sha256'])
    if evidence.get('embedded_manifest'):
        assert evidence['embedded_manifest'] == evidence['source_static_manifest_sha256']
        assert sha256((crate / 'src/web/assets.rs').read_bytes()) == evidence['firmware_original_selector_sha256']
    else:
        assert evidence['source_static_manifest_sha256'] == sha256((DASHBOARD / 'dist/asset-manifest.json').read_bytes()), 'compiled frontend changed: prepare and compile again'
    assert (crate / 'src/web/host_e2e.rs').exists()
    # The source checkout can advance independently after preparation.
    # Validate the exact immutable staged crate, including the test shim.
    verify_staged(crate, evidence)
    print('Testing pinned firmware commit', evidence['firmware_git_sha'], flush=True)
    if evidence.get('legacy_baseline'):
        assert evidence.get('embedded_manifest') == BASELINE_MANIFEST
        print('LEGACY BASELINE ONLY: PCM automatic expiry not asserted; not final release acceptance', flush=True)
    # Cargo build step is performed separately to avoid silent long-running
    # compile or unintended live host startup if the tool is interrupted.
    with tempfile.TemporaryDirectory(prefix='private-snap-',dir=STAGE) as private:
        directory = Path(private)
        os.chmod(directory, 0o700)
        with server(crate, directory, True) as base:
            if evidence.get("production_listener"):
                check_production_boundary(base)
            real_browser_checks(base, directory, evidence['firmware_source_js'], evidence['current_dashboard_js'], assets, evidence.get('legacy_baseline', False))
        write_snapshot(directory, sample())
        with server(crate, directory, False) as base:
            code, _, body = http(base)
            assert code == 503 and b'unavailable' in body
            code, _, body = http(base, '/admin.html')
            assert code == 200
            print('PASS context-disabled listener refuses optional PCM telemetry (503), even when file exists',flush=True)
    print('PASS test servers killed and private test snapshots destroyed', flush=True)


if __name__ == '__main__':
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('--prepare', action='store_true')
    cli.add_argument('--run', action='store_true')
    cli.add_argument('--firmware-repo', type=Path, default=FIRMWARE_DEFAULT)
    cli.add_argument('--firmware-revision', default='HEAD', help='Git commit/ref resolved once during prepare')
    cli.add_argument('--production-listener', action='store_true', help='use actual WebServer bind/run (ISSUE264 or later)')
    cli.add_argument('--embedded-manifest', help='require exact embedded asset manifest SHA-256; no asset overlay')
    cli.add_argument('--legacy-baseline', action='store_true', help='explicit known old baseline; skip PCM auto-expiry check only')
    options = cli.parse_args()
    if options.prepare:
        prepare(options.firmware_repo, options.firmware_revision, options.production_listener, options.embedded_manifest, options.legacy_baseline)
    if options.run:
        run()
    if not options.prepare and not options.run:
        cli.error('pass --prepare or --run')
