"""Real-website capture + handoff check with the production extension and an isolated Core.

For each page: play the media, compare what the extension lists against the
media requests the page actually made, then hand the extension's top candidate
to an isolated Core through the real NativeHost and probe the output file.
"""
from __future__ import annotations

import argparse
import contextlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
import traceback
import zipfile

from selenium import webdriver
from selenium.webdriver.firefox.options import Options as FirefoxOptions
from selenium.webdriver.firefox.service import Service as FirefoxService

from selenium.common.exceptions import TimeoutException
from selenium.webdriver.common.by import By

sys.path.insert(0, str(Path(__file__).resolve().parent))
from smoke_extension_media import _find_edge, _find_firefox, _hover_video, _overlay_state  # noqa: E402
from smoke_extension_takeover import EXTENSION_ID, _create_driver, _registered_host  # noqa: E402
from smoke_v7_portable_app import Pipe, wait  # noqa: E402
from validation_workspace import test_tmp  # noqa: E402

MEDIA_RE = re.compile(r'\.(m3u8|mpd|mp4|m4s|m4v|m4a|webm|ts|mp3|aac|ogg|ogv|oga|opus|flv|mov|mkv|wav|flac)(?:$|[?#])', re.I)

CASES = [
    # name, kind, page, play selectors
    ("hlsjs-vod", "HLS 点播 (hls.js)", "https://hlsjs.video-dev.org/demo/?src=https%3A%2F%2Ftest-streams.mux.dev%2Fx36xhzz%2Fx36xhzz.m3u8", []),
    ("hlsjs-apple-fmp4", "HLS fMP4 多音轨/字幕 (Apple)", "https://hlsjs.video-dev.org/demo/?src=https%3A%2F%2Fdevstreaming-cdn.apple.com%2Fvideos%2Fstreaming%2Fexamples%2Fimg_bipbop_adv_example_fmp4%2Fmaster.m3u8", []),
    ("hlsjs-live", "HLS 直播 (Unified Streaming)", "https://hlsjs.video-dev.org/demo/?src=https%3A%2F%2Fdemo.unified-streaming.com%2Fk8s%2Flive%2Fstable%2Flive.isml%2F.m3u8", []),
    ("hlsjs-aes", "HLS AES-128 加密", "https://hlsjs.video-dev.org/demo/?src=https%3A%2F%2Fdemo.unified-streaming.com%2Fk8s%2Ffeatures%2Fstable%2Fvideo%2Ftears-of-steel%2Ftears-of-steel.ism%2F.m3u8%3Faes%3D1", []),
    ("dashjs", "DASH (dash.js)", "https://reference.dashif.org/dash.js/latest/samples/getting-started/manual-load-single-video.html", ['button[title="Play/Pause"]']),
    ("shaka-dash", "DASH 多音轨+字幕 (Shaka)", "https://shaka-player-demo.appspot.com/demo/#audiolang=en-US;textlang=en-US;uilang=en-US;asset=https://storage.googleapis.com/shaka-demo-assets/angel-one/dash.mpd;panel=HOME;build=compiled", []),
    ("shaka-widevine", "DRM Widevine (Shaka)", "https://shaka-player-demo.appspot.com/demo/#audiolang=en-US;textlang=en-US;uilang=en-US;asset=https://storage.googleapis.com/shaka-demo-assets/angel-one-widevine/dash.mpd;license=https://cwip-shaka-proxy.appspot.com/no_auth;panel=HOME;build=compiled", []),
    ("vhs-videojs", "HLS (Video.js VHS)", "https://videojs-http-streaming.netlify.app/", []),
    ("w3schools-mp4", "直链 MP4 <video>", "https://www.w3schools.com/html/html5_video.asp", []),
    ("w3schools-audio", "直链音频 <audio>", "https://www.w3schools.com/html/html5_audio.asp", []),
    ("archive-org", "Internet Archive MP4", "https://archive.org/details/BigBuckBunny_124", []),
    ("wikimedia-webm", "Wikimedia WebM", "https://commons.wikimedia.org/wiki/File:Big_Buck_Bunny_4K.webm", []),
    ("plyr", "Plyr 播放器 MP4", "https://plyr.io/", ['button.plyr__control--overlaid']),
    ("vimeo", "Vimeo (分片)", "https://player.vimeo.com/video/76979871", []),
    ("dailymotion", "Dailymotion (HLS)", "https://geo.dailymotion.com/player.html?video=x7tgad0", []),
    ("ted", "TED (HLS)", "https://www.ted.com/talks/sir_ken_robinson_do_schools_kill_creativity", []),
    ("bilibili", "哔哩哔哩 (DASH m4s 音视频分离)", "https://www.bilibili.com/video/BV1xx411c7mD", []),
    ("youtube", "YouTube (MSE/SABR)", "https://www.youtube.com/watch?v=aqz-KE-bpKQ", []),
    ("soundcloud", "SoundCloud (HLS 音频)", "https://soundcloud.com/forss/flickermood", ['a.playButton', 'button.playButton']),
    ("reddit", "Reddit 视频 (DASH/HLS)", "https://www.reddit.com/r/videos/comments/1c0qxd8/", []),
    ("cctv-live", "央视直播 (HLS)", "https://tv.cctv.com/live/cctv13/", []),
    ("twitch", "Twitch 直播", "https://www.twitch.tv/directory/all", []),
]


def media_requests(driver) -> list[str]:
    urls: list[str] = []
    def collect():
        try:
            urls.extend(driver.execute_script("return performance.getEntriesByType('resource').map(e=>e.name)"))
        except Exception:
            pass
        for frame in driver.find_elements(By.TAG_NAME, 'iframe'):
            try:
                driver.switch_to.frame(frame)
                collect()
            except Exception:
                pass
            finally:
                driver.switch_to.parent_frame()
    driver.switch_to.default_content()
    collect()
    driver.switch_to.default_content()
    return sorted({u for u in urls if MEDIA_RE.search(u.split('?')[0] + ('?' if '?' in u else ''))})


def play(driver, selectors):
    driver.switch_to.default_content()
    for selector in selectors:
        for element in driver.find_elements(By.CSS_SELECTOR, selector):
            with contextlib.suppress(Exception):
                if element.is_displayed():
                    element.click()
                    break
    def visit():
        driver.execute_script("""
          const all=[];const v=r=>{r.querySelectorAll('video,audio').forEach(m=>all.push(m));r.querySelectorAll('*').forEach(e=>e.shadowRoot&&v(e.shadowRoot));};v(document);
          all.forEach(m=>{m.muted=true;m.play().catch(()=>{});});""")
        for video in driver.find_elements(By.TAG_NAME, 'video'):
            with contextlib.suppress(Exception):
                if video.is_displayed():
                    _hover_video(driver, video)
                    break
        for frame in driver.find_elements(By.TAG_NAME, 'iframe'):
            try:
                driver.switch_to.frame(frame)
                visit()
            except Exception:
                pass
            finally:
                driver.switch_to.parent_frame()
    with contextlib.suppress(Exception):
        visit()
    driver.switch_to.default_content()


def media_elements(driver):
    driver.switch_to.default_content()
    return driver.execute_script("""
      const all=[];const v=r=>{r.querySelectorAll('video,audio').forEach(m=>all.push(m));r.querySelectorAll('*').forEach(e=>e.shadowRoot&&v(e.shadowRoot));};v(document);
      return all.map(m=>({tag:m.tagName,src:m.currentSrc,t:m.currentTime,d:m.duration,w:m.videoWidth||0,h:m.videoHeight||0,paused:m.paused}));""")


FIREFOX_ID = 'hls-downloader-store@ciaooo55.com'
FIREFOX_UUID = '6f1c2d3e-4a5b-4c6d-8e7f-90a1b2c3d4e5'


def create_driver(args, root):
    extension = args.extension.resolve()
    if args.browser != 'firefox':
        binary = args.browser_binary or _find_edge()
        return _create_driver(args.browser, binary, extension, root / 'profile', root / 'browser-dl',
                              args.driver, headed=args.headed)
    options = FirefoxOptions()
    options.binary_location = str(args.browser_binary or _find_firefox())
    if not args.headed:
        options.add_argument('-headless')
    os.environ['MOZ_REMOTE_ALLOW_SYSTEM_ACCESS'] = '1'
    options.set_preference('extensions.webextensions.uuids', json.dumps({FIREFOX_ID: FIREFOX_UUID}))
    options.set_preference('media.autoplay.default', 0)
    options.set_preference('media.autoplay.blocking_policy', 0)
    options.set_preference('browser.shell.checkDefaultBrowser', False)
    options.set_preference('browser.aboutwelcome.enabled', False)
    driver = webdriver.Firefox(service=FirefoxService(executable_path=str(args.driver) if args.driver else None,
                                                      service_args=['--profile-root', str(root)]), options=options)
    addon = root / 'extension.xpi'
    with zipfile.ZipFile(addon, 'w', zipfile.ZIP_DEFLATED) as archive:
        for path in extension.rglob('*'):
            if path.is_file():
                archive.write(path, path.relative_to(extension).as_posix())
    driver.install_addon(str(addon), temporary=True)
    return driver


def handoff_ids(core):
    return {json.loads(x)['id'] for x in core({'type': 'load_handoffs', 'request_id': 1})['items']}


def task_ids(core):
    return {t['task_id'] for t in core({'type': 'snapshot', 'request_id': 1})['tasks']}


def list_resources(driver, page_url):
    return driver.execute_async_script("""
      const [url, done] = arguments;
      chrome.tabs.query({}).then(tabs => {
        const tab = tabs.find(t => t.url === url) || tabs.find(t => !t.url.startsWith('chrome-extension'));
        chrome.runtime.sendMessage({type:'list', tabId: tab.id, scope: 'tab'}).then(done, e => done({error:String(e)}));
      });""", page_url)


def run_case(driver, control, record, selectors, args, report_path, core, pending_downloads):
    driver.switch_to.window(control)
    driver.switch_to.new_window('tab')
    tab = driver.current_window_handle
    try:
        driver.get(record['page'])
    except TimeoutException:
        record['page_load_timed_out'] = True
    if record['name'] == 'twitch':
        with contextlib.suppress(Exception):
            time.sleep(5)
            link = driver.execute_script(
                r"return [...document.querySelectorAll('a[href]')].map(a=>a.href)"
                r".find(h=>/^https:\/\/www\.twitch\.tv\/[a-z0-9_]+$/i.test(h)&&!/directory|search|downloads|turbo|settings/.test(h))")
            if link:
                record['page'] = link
                driver.get(link)
    deadline = time.monotonic() + args.watch
    while time.monotonic() < deadline:
        play(driver, selectors)
        time.sleep(2)
    record['title'] = driver.title
    record['final_url'] = driver.current_url
    record['media_elements'] = media_elements(driver)
    record['network_media'] = media_requests(driver)[:60]
    with contextlib.suppress(Exception):
        state = _overlay_state(driver)
        record['overlay'] = {'labels': state['labels'], 'resourceIds': state['resourceIds']}
    driver.save_screenshot(str(report_path.with_name(f'{report_path.stem}-{record["name"]}.png')))
    page_url = driver.current_url
    driver.switch_to.window(control)
    listed = list_resources(driver, page_url)
    if not isinstance(listed, list):
        record['list_error'] = listed
        listed = []
    record['extension_resources'] = [
        {k: r.get(k) for k in ('id', 'url', 'kind', 'mimeType', 'audioUrl', 'quality', 'width', 'height', 'duration',
                               'isLive', 'drmProtected', 'size', 'estimatedSize', 'title', 'filename', 'confidence',
                               'evidence', 'frameId', 'variants', 'audioTracks')}
        for r in listed]
    if args.download and listed:
        overlay_ids = record.get('overlay', {}).get('resourceIds') or []
        candidate = next((r for r in listed if r['id'] in overlay_ids), listed[0])
        record['download_candidate'] = {'url': candidate.get('url'), 'from_overlay': candidate['id'] in overlay_ids}
        if candidate.get('drmProtected'):
            record['download'] = {'skipped': 'drmProtected'}
        else:
            before = handoff_ids(core)
            before_tasks = task_ids(core)
            response = driver.execute_async_script(
                "const [r, done]=arguments; chrome.runtime.sendMessage({type:'download-now', resource:r})"
                ".then(done, e=>done({ok:false,error:String(e)}));", candidate)
            record['download_now'] = ({k: response.get(k) for k in ('ok', 'error', 'status', 'reason', 'message')}
                                      if isinstance(response, dict) else response)
            try:
                def pending():
                    rows = [json.loads(x) for x in core({'type': 'load_handoffs', 'request_id': 1})['items']]
                    return next((r for r in rows if r['id'] not in before), None)
                handoff = wait(pending, 'handoff not queued', 30)
                offer = handoff.get('offer', {})
                accepted = core({'type': 'command', 'request_id': 1, 'command': {
                    'kind': 'accept_handoff', 'handoff_id': handoff['id'], 'filename': '', 'download_dir': '',
                    'trusted_ui': True, 'suppress_site_kind': False}})
                record['handoff'] = {'status': handoff.get('status'), 'accept': accepted.get('type'),
                                     'offer_kind': offer.get('kind'), 'offer_filename': offer.get('filename'),
                                     'accept_error': accepted.get('message') if accepted.get('type') == 'error' else None}
                found = wait(lambda: [t for t in core({'type': 'snapshot', 'request_id': 1})['tasks']
                                      if t['task_id'] not in before_tasks], 'task not created', 20)
                record['task_id'] = found[0]['task_id']
                pending_downloads.append(record)
            except Exception as error:
                record['download'] = {'error': str(error)}
    driver.switch_to.window(tab)
    driver.close()
    driver.switch_to.window(control)


def collect_downloads(args, core, pending_downloads, result):
    deadline = time.monotonic() + args.download_timeout
    while pending_downloads and time.monotonic() < deadline:
        tasks = {t['task_id']: t for t in core({'type': 'snapshot', 'request_id': 1})['tasks']}
        if all(tasks.get(r['task_id'], {}).get('status') in ('completed', 'failed', 'canceled', None) for r in pending_downloads):
            break
        time.sleep(2)
    tasks = {t['task_id']: t for t in core({'type': 'snapshot', 'request_id': 1})['tasks']}
    ffprobe = Path(args.ffmpeg).with_name('ffprobe.exe')
    for record in pending_downloads:
        task = tasks.get(record['task_id'])
        if not task:
            continue
        record['download'] = {k: task.get(k) for k in ('status', 'output_path', 'downloaded_bytes', 'total_bytes',
                                                        'error_message', 'is_live')}
        output = task.get('output_path')
        if output and Path(output).is_file() and ffprobe.is_file():
            probe = subprocess.run([str(ffprobe), '-v', 'error', '-show_entries',
                                    'format=duration,size,format_name:stream=codec_type,codec_name,width,height',
                                    '-of', 'json', output], capture_output=True, text=True, timeout=60)
            record['download']['ffprobe'] = json.loads(probe.stdout or '{}') if probe.returncode == 0 else probe.stderr[-500:]
    result['tasks_raw'] = list(tasks.values())


def run(args):
    report_path = args.report.resolve()
    report_path.parent.mkdir(parents=True, exist_ok=True)
    result = {"browser": args.browser, "cases": []}
    root = Path(tempfile.mkdtemp(prefix='real-sites-', dir=test_tmp()))
    resources = root / 'app/resources'
    resources.mkdir(parents=True)
    for name, source in {'HLSDownloaderEngine.exe': args.engine, 'HLSDownloaderNativeHost.exe': args.host,
                         'HLSDownloaderPresenter.exe': args.host}.items():
        os.link(source.resolve(), resources / name)
    downloads = root / 'downloads'
    downloads.mkdir()
    pipe_name = rf'\\.\pipe\HLSDownloader.real-sites.{os.getpid()}'
    os.environ.update({'HLS_V7_DATA_DIR': str(root / 'data'), 'HLS_V7_DOWNLOAD_DIR': str(downloads),
                       'HLS_V7_PIPE': pipe_name, 'HLS_FFMPEG': str(args.ffmpeg)})
    for name in ('HLS_V7_CORE_TCP', 'HLS_V7_CORE_BIND'):
        os.environ.pop(name, None)

    def core(value):
        pipe = Pipe(pipe_name)
        try:
            return pipe.request(value)
        finally:
            pipe.close()

    log = (root / 'core.log').open('w', encoding='utf-8')
    engine = subprocess.Popen([str(resources / 'HLSDownloaderEngine.exe')], cwd=resources, stdout=log, stderr=log,
                              creationflags=subprocess.CREATE_NO_WINDOW)
    def ready():
        try:
            Pipe(pipe_name).close(); return True
        except OSError:
            return False
    wait(ready, 'Core pipe', 30)
    configured = core({"type": "store_settings", "request_id": 1, "values": {
        "download_dir": str(downloads), "legal_terms_accepted": True, "live_record_max_minutes": 1,
        "download_subtitles": False}})
    assert configured.get('type') != 'error', configured
    manifest = root / 'host.json'
    manifest.write_text(json.dumps({'name': 'com.ciaooo55.hls_downloader', 'description': 'real-sites',
        'path': str(resources / 'HLSDownloaderNativeHost.exe'), 'type': 'stdio',
        **({'allowed_extensions': [FIREFOX_ID]} if args.browser == 'firefox'
           else {'allowed_origins': [f'chrome-extension://{EXTENSION_ID}/']})}), encoding='utf-8')
    pending_downloads = []
    driver = None
    try:
        with _registered_host(manifest, args.browser):
            driver = create_driver(args, root)
            driver.set_page_load_timeout(40)
            if args.browser == 'firefox':
                # Marionette 不能直接导航到 moz-extension://，由页面脚本跳转。
                before = set(driver.window_handles)
                with driver.context(driver.CONTEXT_CHROME):
                    driver.execute_script(
                        'gBrowser.selectedTab = gBrowser.addTab(arguments[0], '
                        '{triggeringPrincipal: Services.scriptSecurityManager.getSystemPrincipal()})',
                        f'moz-extension://{FIREFOX_UUID}/popup.html')
                time.sleep(2)
                driver.switch_to.window((set(driver.window_handles) - before).pop())
            else:
                driver.get(f'chrome-extension://{EXTENSION_ID}/popup.html')
            control = driver.current_window_handle
            for name, kind, page, selectors in CASES:
                if args.case and name not in args.case:
                    continue
                record = {"name": name, "kind": kind, "page": page}
                print(f'== {name}', flush=True)
                try:
                    run_case(driver, control, record, selectors, args, report_path, core, pending_downloads)
                except Exception as error:
                    record['error'] = f'{error}\n{traceback.format_exc()[-1500:]}'
                    with contextlib.suppress(Exception):
                        driver.switch_to.window(control)
                result['cases'].append(record)
                report_path.write_text(json.dumps(result, ensure_ascii=False, indent=2), encoding='utf-8')
                print(json.dumps({'case': name, 'resources': len(record.get('extension_resources', [])),
                                  'network': len(record.get('network_media', [])),
                                  'error': record.get('error', '')[:200]}, ensure_ascii=False), flush=True)
        collect_downloads(args, core, pending_downloads, result)
    finally:
        report_path.write_text(json.dumps(result, ensure_ascii=False, indent=2), encoding='utf-8')
        if driver:
            with contextlib.suppress(Exception):
                driver.quit()
        engine.terminate()
        log.close()
    print(f'workspace: {root}')
    return result


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--extension', type=Path, required=True)
    parser.add_argument('--engine', type=Path, required=True)
    parser.add_argument('--host', type=Path, required=True)
    parser.add_argument('--ffmpeg', type=Path, required=True)
    parser.add_argument('--driver', type=Path)
    parser.add_argument('--report', type=Path, required=True)
    parser.add_argument('--case', action='append')
    parser.add_argument('--watch', type=float, default=20)
    parser.add_argument('--download', action='store_true')
    parser.add_argument('--download-timeout', type=float, default=300)
    parser.add_argument('--headed', action='store_true')
    parser.add_argument('--browser', choices=('edge', 'chrome', 'firefox'), default='edge')
    parser.add_argument('--browser-binary', type=Path)
    run(parser.parse_args())
