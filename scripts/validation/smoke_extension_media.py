"""Real Edge/Firefox smoke for content-script media ownership.

The test uses an isolated temporary browser profile and local HTTP server. It
does not require the desktop app and never modifies the user's browser profile.
Build the Chromium extension before running it.
"""

from __future__ import annotations

import argparse
import contextlib
import functools
import http.server
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from urllib.parse import urlsplit
import zipfile

from selenium import webdriver
from selenium.webdriver import ActionChains
from selenium.webdriver.common.by import By
from selenium.webdriver.edge.options import Options as EdgeOptions
from selenium.webdriver.edge.service import Service as EdgeService
from selenium.webdriver.firefox.options import Options as FirefoxOptions
from selenium.webdriver.firefox.service import Service as FirefoxService
from selenium.webdriver.support.ui import WebDriverWait

from verify_v7_received_regression import MEDIA_MODES, candidate_media_identity


EDGE_CANDIDATES = (
    Path(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
    Path(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"),
)
FIREFOX_CANDIDATES = (
    Path(r"C:\Program Files\Mozilla Firefox\firefox.exe"),
    Path(r"C:\Program Files (x86)\Mozilla Firefox\firefox.exe"),
)


class QuietStaticHandler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, _format: str, *_args) -> None:
        pass

    def do_POST(self):
        if self.path != '/encrypted.mp4':
            self.send_error(404)
            return
        size = int(self.headers.get('Content-Length', '0'))
        if not 0 < size <= 8 * 1024 * 1024:
            self.send_error(413)
            return
        self.server.encrypted_media = self.rfile.read(size)
        self.send_response(204)
        self.end_headers()

    def do_GET(self):
        if self.path == '/encrypted.mp4':
            payload = self.server.encrypted_media
            self.send_response(200)
            self.send_header('Content-Type', 'application/octet-stream')
            self.send_header('Content-Length', str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
        else:
            super().do_GET()


@contextlib.contextmanager
def browser_workspace(parent: Path):
    """Keep a cleanup failure from discarding completed browser assertions."""
    root = Path(tempfile.mkdtemp(prefix="hls-extension-smoke-", dir=parent)).resolve()
    cleanup = {"complete": False, "path": str(root)}
    try:
        yield root, cleanup
    finally:
        # Edge's BITS files can stay locked briefly after WebDriver has quit.
        # This directory was created here, inside the designated test workspace.
        for attempt in range(5):
            try:
                shutil.rmtree(root)
                cleanup["complete"] = True
                break
            except OSError as error:
                if attempt == 4:
                    cleanup["error"] = str(error)
                    print(f"Browser workspace retained: {root}: {error}", file=sys.stderr)
                else:
                    time.sleep(0.25 * (attempt + 1))


PAGE = """<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8"><link rel="icon" href="data:,"><title>Extension media smoke</title>
<style>body{margin:20px;background:#111;color:#eee;font:16px sans-serif}video{display:block;width:640px;height:360px;background:#000}iframe{display:block;width:720px;height:440px;border:1px solid #555}</style>
</head><body><h1 id="mode"></h1><div id="mount"></div><script>
const mode = new URL(location.href).searchParams.get('mode') || 'direct';
document.querySelector('#mode').textContent = mode;
const mount = document.querySelector('#mount');
window.mediaOwnership=[];
window.addEventListener('__hls_downloader_mse__',event=>window.mediaOwnership.push(JSON.parse(event.detail)));
function video() { const value=document.createElement('video'); value.controls=true; value.autoplay=true; value.muted=true; value.loop=true; return value; }
function append(buffer, bytes) {
  return new Promise((resolve,reject) => { buffer.addEventListener('updateend',resolve,{once:true}); buffer.addEventListener('error',reject,{once:true}); buffer.appendBuffer(bytes); });
}
async function appendUrl(buffer, url) { await append(buffer, new Uint8Array(await (await fetch(url)).arrayBuffer())); }
function mseVideo(channel) {
  const value=video(); mount.append(value); const source=new MediaSource(); value.src=URL.createObjectURL(source);
  source.addEventListener('sourceopen', async () => {
    const buffer=source.addSourceBuffer('video/mp4; codecs="avc1.64001e, mp4a.40.2"');
    const reader=(await fetch('/stream.mp4?channel='+encodeURIComponent(channel))).body.getReader();
    while (true) {
      const result=await reader.read(); if (result.done) break;
      await append(buffer, result.value);
    }
    if (source.readyState === 'open') source.endOfStream();
    await value.play();
  }, {once:true});
}
function mseSlicedVideo() {
  const value=video(); mount.append(value); const source=new MediaSource(); value.src=URL.createObjectURL(source);
  source.addEventListener('sourceopen', async () => {
    const buffer=source.addSourceBuffer('video/mp4; codecs="avc1.64001e, mp4a.40.2"');
    const response=await fetch('/stream.mp4?channel=sliced');
    const copied=new Uint8Array(await response.arrayBuffer()).slice();
    await append(buffer,copied);
    if (source.readyState === 'open') source.endOfStream(); await value.play();
  }, {once:true});
}
function mseEncryptedVideo() {
  const value=video(); mount.append(value); const source=new MediaSource(); value.src=URL.createObjectURL(source);
  source.addEventListener('sourceopen', async () => {
    const buffer=source.addSourceBuffer('video/mp4; codecs="avc1.64001e, mp4a.40.2"');
    const key=await crypto.subtle.importKey('raw',new Uint8Array(16),'AES-CBC',false,['encrypt','decrypt']);
    const algorithm={name:'AES-CBC',iv:new Uint8Array(16)};
    const original=await (await fetch('/stream.mp4?channel=plain')).arrayBuffer();
    const encrypted=await crypto.subtle.encrypt(algorithm,key,original);
    await fetch('/encrypted.mp4',{method:'POST',body:encrypted});
    const downloaded=await (await fetch('/encrypted.mp4')).arrayBuffer();
    const decrypted=await crypto.subtle.decrypt(algorithm,key,downloaded);
    URL.createObjectURL(new Blob([decrypted],{type:'video/mp4'}));
    await append(buffer,new Uint8Array(decrypted));
    if(source.readyState==='open') source.endOfStream(); await value.play();
  },{once:true});
}
function mseWorkerVideo(channel='worker', dedicated=false) {
  const value=video(); mount.append(value); const source=new MediaSource(); value.src=URL.createObjectURL(source);
  source.addEventListener('sourceopen', async () => {
    const buffer=source.addSourceBuffer('video/mp4; codecs="avc1.64001e, mp4a.40.2"');
    const worker=new Worker('/media-worker.js');
    const chunkMeta={level:0,sn:1,id:0,part:-1};
    const output=new Promise(resolve=>worker.addEventListener('message',event=>resolve(event.data.data.remuxResult.video.data1),{once:true}));
    const bytes=await new Promise(resolve=>{
      const xhr=new XMLHttpRequest(); xhr.open('GET','/stream.mp4?channel='+encodeURIComponent(channel)); xhr.responseType='arraybuffer';
      xhr.onreadystatechange=()=>{if(xhr.readyState===4 && xhr.status===200) resolve(xhr.response);}; xhr.send();
    });
    worker.postMessage({cmd:'demux',...(dedicated ? {} : {instanceNo:0}),chunkMeta,data:bytes},[bytes]);
    const transformed=new Uint8Array(await output); const combined=new Uint8Array(transformed.length); combined.set(transformed);
    await append(buffer,combined); worker.terminate();
    if(source.readyState==='open') source.endOfStream(); await value.play();
  },{once:true});
}
function hlsVideo() {
  const value=video(); mount.append(value); const source=new MediaSource(); value.src=URL.createObjectURL(source);
  source.addEventListener('sourceopen', async () => {
    const buffer=source.addSourceBuffer('video/mp4; codecs="avc1.64001e"');
    const response=await fetch('/hls/index.m3u8?token=browser-smoke'); const text=await response.text();
    const map=text.match(/#EXT-X-MAP:URI="([^"]+)"/i)?.[1];
    const segments=text.split(/\\r?\\n/).map(line=>line.trim()).filter(line=>line && !line.startsWith('#'));
    if (map) await appendUrl(buffer, new URL(map,response.url));
    for (const segment of segments) await appendUrl(buffer,new URL(segment,response.url));
    if (source.readyState === 'open') source.endOfStream(); await value.play();
  }, {once:true});
}
function llHlsVideo() {
  const value=video(); mount.append(value); const source=new MediaSource(); value.src=URL.createObjectURL(source);
  source.addEventListener('sourceopen', async () => {
    const buffer=source.addSourceBuffer('video/mp4; codecs="avc1.64001e"');
    const response=await fetch('/llhls/index.m3u8?token=browser-smoke'); const text=await response.text();
    const map=text.match(/#EXT-X-MAP:URI="([^"]+)"/i)?.[1];
    const parts=[...text.matchAll(/#EXT-X-PART:[^\\r\\n]*?URI="([^"]+)"/gi)].map(match=>match[1]);
    if (map) await appendUrl(buffer,new URL(map,response.url));
    for (const part of parts) await appendUrl(buffer,new URL(part,response.url));
    if (source.readyState === 'open') source.endOfStream(); await value.play();
  }, {once:true});
}
function dashVideo(manifest='/dash/manifest.mpd?token=browser-smoke', low=false) {
  const value=video(); mount.append(value); const source=new MediaSource(); value.src=URL.createObjectURL(source);
  source.addEventListener('sourceopen', async () => {
    const buffer=source.addSourceBuffer('video/mp4; codecs="avc1.64001e"');
    const response=await fetch(manifest); const text=await response.text(); value.dataset.manifest=response.url;
    const xml=new DOMParser().parseFromString(text,'application/xml');
    const representations=[...xml.querySelectorAll('Representation')].filter(item => (item.getAttribute('mimeType')||item.parentElement?.getAttribute('mimeType')||'').startsWith('video/'));
    const representation=low ? representations.sort((a,b)=>Number(a.getAttribute('height'))-Number(b.getAttribute('height')))[0] : representations[0];
    const template=representation?.querySelector('SegmentTemplate') || representation?.parentElement?.querySelector('SegmentTemplate');
    const id=representation?.getAttribute('id') || '0'; const start=Number(template?.getAttribute('startNumber')||1);
    const resolve=(pattern,number) => pattern.replace(/\\$RepresentationID\\$/g,id).replace(/\\$Number(?:%0(\\d+)d)?\\$/g,(_all,width)=>String(number).padStart(Number(width||0),'0'));
    await appendUrl(buffer,new URL(resolve(template.getAttribute('initialization'),start),response.url));
    for(let number=start;number<start+4;number++) await appendUrl(buffer,new URL(resolve(template.getAttribute('media'),number),response.url));
    if (source.readyState === 'open') source.endOfStream(); await value.play();
  }, {once:true});
}
function unknownDashVideo() {
  const value=video(); mount.append(value); const source=new MediaSource(); value.src=URL.createObjectURL(source);
  source.addEventListener('sourceopen', async () => {
    const buffer=source.addSourceBuffer('video/mp4; codecs="avc1.64001e"');
    await fetch('/dash/other.mpd');
    await appendUrl(buffer,'/dash/init-0.m4s');
    for(let number=1;number<=4;number++) await appendUrl(buffer,'/dash/chunk-0-'+String(number).padStart(5,'0')+'.m4s');
    if(source.readyState==='open') source.endOfStream(); await value.play();
  },{once:true});
}
if (mode === 'dual-source') {
  const value=video();
  for (const name of ['chosen','unused']) { const source=document.createElement('source');source.src='/stream.mp4?player='+name;source.type='video/mp4';value.append(source); }
  mount.append(value);
} else if (mode === 'srcdoc') {
  const frame=document.createElement('iframe');
  frame.srcdoc='<video controls autoplay muted loop width="640" height="360" src="'+location.origin+'/stream.mp4?player=srcdoc"></video>';
  mount.append(frame);
} else if (mode === 'shadow') {
  const host=document.createElement('section'); mount.append(host);
  const root=host.attachShadow({mode:'open'}); const value=video(); value.src='/stream.mp4?player=shadow'; root.append(value);
} else if (mode === 'geometry') {
  const host=document.createElement('section'); mount.append(host);
  const root=host.attachShadow({mode:'open'});
  root.innerHTML='<style>#primary,#secondary{width:640px;overflow:hidden}</style><div id="primary"><slot name="primary"></slot></div><div id="secondary"><slot name="secondary"></slot></div>';
  const value=video(); value.slot='primary'; value.src='/stream.mp4?player=geometry'; host.append(value);
  window.geometryRoot=root;
} else if (mode === 'dynamic-shadow') {
  const host=document.createElement('section'); mount.append(host);
  setTimeout(() => { const root=host.attachShadow({mode:'open'}); const value=video(); value.src='/stream.mp4?player=dynamic-shadow'; root.append(value); }, 1200);
} else if (mode === 'mse') {
  mseVideo('single');
} else if (mode === 'mse-sliced') {
  mseSlicedVideo();
} else if (mode === 'mse-encrypted') {
  mseEncryptedVideo();
} else if (mode === 'mse-worker') {
  mseWorkerVideo();
} else if (mode === 'mse-worker-dedicated') {
  mseWorkerVideo('worker-dedicated',true);
} else if (mode === 'multi-worker') {
  mseWorkerVideo('worker-one',true); mseWorkerVideo('worker-two',true);
} else if (mode === 'multi-mse') {
  mseVideo('one'); mseVideo('two');
} else if (mode === 'hls-mse') {
  hlsVideo();
} else if (mode === 'll-hls-mse') {
  llHlsVideo();
} else if (mode === 'dash-mse') {
  dashVideo();
} else if (mode === 'dash-low-mse') {
  dashVideo('/dash/low.mpd',true);
} else if (mode === 'multi-dash-mse') {
  dashVideo('/dash/one.mpd',true); dashVideo('/dash/two.mpd',true);
} else if (mode === 'dash-unknown-mse') {
  unknownDashVideo();
} else if (mode === 'iframe' || mode === 'cross-iframe') {
  const frame=document.createElement('iframe');
  const host=mode === 'cross-iframe' ? 'localhost' : location.hostname;
  frame.src=location.protocol+'//'+host+':'+location.port+'/index.html?mode=direct&nested=1';
  mount.append(frame);
} else if (mode === 'ad-direct') {
  const value=video(); value.src='/stream.mp4?ad=preroll'; mount.append(value);
  setTimeout(() => { value.src='/stream.mp4?player=main'; void value.play().catch(()=>{}); }, 1200);
} else if (mode === 'spa') {
  const value=video(); value.src='/stream.mp4?player=spa-one'; mount.append(value);
  setTimeout(() => {
    history.pushState({},'',location.pathname+'?mode=spa&route=two');
    value.src='/stream.mp4?player=spa-two';
    void value.play().catch(()=>{});
  }, 1200);
} else if (mode === 'empty-video-src') {
  // Browser DOM URL getters resolve src="" to the document URL. This mirrors
  // controller pages that mount an empty player before assigning the stream.
  const value=video(); value.setAttribute('src',''); mount.append(value);
  setTimeout(() => { value.src='/stream.mp4?player=after-empty'; void value.play().catch(()=>{}); }, 1200);
} else {
  const value=video(); value.src='/stream.mp4?player=direct'; mount.append(value);
}
</script></body></html>"""


def _find_edge() -> Path:
    for path in EDGE_CANDIDATES:
        if path.is_file():
            return path
    raise RuntimeError("Microsoft Edge 未安装在标准路径")


def _find_firefox() -> Path:
    for path in FIREFOX_CANDIDATES:
        if path.is_file():
            return path
    raise RuntimeError("Firefox 未安装在已知路径")


def _fit_browser_window(driver, width: int = 1280, height: int = 900) -> dict:
    screen = driver.execute_script("""
        return {
            left: Number(screen.availLeft || 0),
            top: Number(screen.availTop || 0),
            width: Number(screen.availWidth),
            height: Number(screen.availHeight)
        };
    """)
    try:
        screen_left, screen_top = int(screen["left"]), int(screen["top"])
        screen_width, screen_height = int(screen["width"]), int(screen["height"])
    except (TypeError, ValueError) as error:
        raise RuntimeError("Browser reported an invalid screen work area") from error
    if screen_width <= 0 or screen_height <= 0:
        raise RuntimeError(f"Browser reported an invalid screen work area: {screen_width}x{screen_height}")
    margin_x = min(16, (screen_width - 1) // 2)
    margin_y = min(16, (screen_height - 1) // 2)
    available_width = screen_width - margin_x * 2
    available_height = screen_height - margin_y * 2
    rect = {
        "x": screen_left + margin_x,
        "y": screen_top + margin_y,
        "width": min(int(width), available_width),
        "height": min(int(height), available_height),
    }
    driver.set_window_rect(**rect)
    return rect


def _make_media(root: Path, ffmpeg: str) -> None:
    command = [
        ffmpeg,
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=640x360:rate=30",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=880:sample_rate=48000",
        "-t",
        "4",
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        "-g",
        "30",
        "-c:a",
        "aac",
        "-movflags",
        "+frag_keyframe+empty_moov+default_base_moof",
        str(root / "stream.mp4"),
    ]
    subprocess.run(command, check=True, timeout=60)
    hls = root / "hls"
    hls.mkdir()
    subprocess.run([
        ffmpeg, "-hide_banner", "-loglevel", "error", "-y", "-i", str(root / "stream.mp4"),
        "-map", "0:v:0", "-c", "copy", "-hls_time", "1", "-hls_segment_type", "fmp4",
        "-hls_playlist_type", "vod", "-hls_fmp4_init_filename", "init.mp4",
        "-hls_segment_filename", str(hls / "segment-%03d.m4s"), str(hls / "index.m3u8"),
    ], check=True, timeout=60, cwd=hls)
    dash = root / "dash"
    dash.mkdir()
    subprocess.run([
        ffmpeg, "-hide_banner", "-loglevel", "error", "-y", "-i", str(root / "stream.mp4"),
        "-map", "0:v:0", "-c", "copy", "-f", "dash", "-seg_duration", "1",
        "-use_template", "1", "-use_timeline", "0",
        "-init_seg_name", "init-$RepresentationID$.m4s",
        "-media_seg_name", "chunk-$RepresentationID$-$Number%05d$.m4s",
        str(dash / "manifest.mpd"),
    ], check=True, timeout=60, cwd=dash)
    for name, prefix in [('low',''), ('one','one-'), ('two','two-'), ('other','other-')]:
        manifest = f'''<MPD type="static" mediaPresentationDuration="PT4S"><Period><AdaptationSet mimeType="video/mp4">
          <SegmentTemplate initialization="{prefix}init-$RepresentationID$.m4s" media="{prefix}chunk-$RepresentationID$-$Number%05d$.m4s" startNumber="1" />
          <Representation id="1" width="1920" height="1080" bandwidth="6000000" />
          <Representation id="0" width="640" height="360" bandwidth="500000" />
        </AdaptationSet></Period></MPD>'''
        (dash / f'{name}.mpd').write_text(manifest, encoding='utf-8')
        if prefix:
            for original in [dash / 'init-0.m4s', *dash.glob('chunk-0-*.m4s')]:
                shutil.copy2(original, dash / (prefix + original.name))
    (root / "media-worker.js").write_text("onmessage=event=>{const {instanceNo,chunkMeta,data}=event.data;const copied=new Uint8Array(data).slice();postMessage({event:'transmuxComplete',instanceNo,data:{chunkMeta,remuxResult:{video:{data1:copied}}}},[copied.buffer]);};", encoding="utf-8")
    (root / "index.html").write_text(PAGE, encoding="utf-8")
    llhls = root / "llhls"
    llhls.mkdir()
    parts = sorted(hls.glob("segment-*.m4s"))
    if not parts:
        raise RuntimeError("FFmpeg 没有生成 HLS 媒体分片")
    llhls_lines = [
        "#EXTM3U",
        "#EXT-X-VERSION:9",
        "#EXT-X-TARGETDURATION:1",
        "#EXT-X-PART-INF:PART-TARGET=1.0",
        "#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=2.0",
        "#EXT-X-MEDIA-SEQUENCE:1",
        '#EXT-X-MAP:URI="../hls/init.mp4"',
        *[f'#EXT-X-PART:DURATION=1.0,URI="../hls/{part.name}"' for part in parts],
        f'#EXT-X-PRELOAD-HINT:TYPE=PART,URI="../hls/{parts[-1].name}"',
    ]
    (llhls / "index.m3u8").write_text("\n".join(llhls_lines) + "\n", encoding="utf-8")


def _media_videos(driver):
    """Return players in the current frame, including open shadow roots."""
    return driver.execute_script("""
        const videos=[];
        function visit(root){root.querySelectorAll('video').forEach(v=>videos.push(v));
          root.querySelectorAll('*').forEach(e=>{if(e.shadowRoot)visit(e.shadowRoot)});}
        visit(document);return videos;
    """)


def _hover_video(driver, video):
    deadline = time.monotonic() + 10
    while not driver.execute_script("return Boolean(document.querySelector('hls-downloader-media-panel')?.shadowRoot?.querySelector('.wrap'))"):
        if time.monotonic() >= deadline:
            raise AssertionError('Extension player UI did not initialize')
        time.sleep(.1)
    ActionChains(driver).move_to_element_with_offset(video, 1, 1).move_to_element(video).perform()


def _current_frame_overlay_state(driver) -> dict:
    return driver.execute_script(
        """
        const labels=[]; const roots=[]; const seen=new Set();
        const visit=(root) => {
          if (!root || seen.has(root)) return; seen.add(root); roots.push(root);
          root.querySelectorAll('*').forEach(element => { if (element.shadowRoot) visit(element.shadowRoot); });
        };
        visit(document);
        const resourceIds=[]; const moreButtons=[]; const panelActions=[]; const panelResources=[];
        roots.forEach(root => root.querySelectorAll('button.video-download').forEach(button => { labels.push(button.innerText.trim()); resourceIds.push(button.dataset.resourceId || ''); }));
        roots.forEach(root => root.querySelectorAll('button.video-more').forEach(button => moreButtons.push(button.getAttribute('aria-label') || button.title || '')));
        roots.forEach(root => root.querySelectorAll('.item-actions button').forEach(button => panelActions.push(button.innerText.trim())));
        roots.forEach(root => root.querySelectorAll('.item').forEach(item => panelResources.push(item.innerText)));
        const videos=[];
        roots.forEach(root => root.querySelectorAll('video').forEach(video => {
          const r=video.getBoundingClientRect(),s=getComputedStyle(video),parent=video.parentElement,ps=parent?getComputedStyle(parent):null;
          videos.push({paused:video.paused,currentTime:video.currentTime,src:video.currentSrc,manifest:video.dataset.manifest||'',readyState:video.readyState,networkState:video.networkState,videoWidth:video.videoWidth,videoHeight:video.videoHeight,error:video.error?.message||'',rect:{x:r.x,y:r.y,width:r.width,height:r.height},style:{display:s.display,visibility:s.visibility,opacity:s.opacity,zIndex:s.zIndex},parentStyle:ps?{tag:parent.tagName,className:String(parent.className||'').slice(0,160),display:ps.display,visibility:ps.visibility,opacity:ps.opacity,zIndex:ps.zIndex}:null});
        }));
        const host=document.querySelector('hls-downloader-media-panel');
        let uiHost=null;
        if(host){
          const r=host.getBoundingClientRect(),s=getComputedStyle(host),shadow=host.shadowRoot;
          const wrap=shadow?.querySelector('.wrap'),panel=shadow?.querySelector('.panel');
          const wr=wrap?.getBoundingClientRect(),ws=wrap?getComputedStyle(wrap):null;
          const pr=panel?.getBoundingClientRect(),ps=panel?getComputedStyle(panel):null;
          const point=wr&&wr.width&&wr.height?document.elementFromPoint(Math.max(0,Math.min(innerWidth-1,wr.x+wr.width/2)),Math.max(0,Math.min(innerHeight-1,wr.y+wr.height/2))):null;
          uiHost={tag:host.tagName,parent:host.parentElement?.tagName||'',rect:{x:r.x,y:r.y,width:r.width,height:r.height},style:{display:s.display,visibility:s.visibility,opacity:s.opacity,zIndex:s.zIndex,position:s.position},shadowRoot:Boolean(shadow),shadowChildren:shadow?.childElementCount||0,wrap:wrap?{className:wrap.className,rect:{x:wr.x,y:wr.y,width:wr.width,height:wr.height},display:ws.display,visibility:ws.visibility,opacity:ws.opacity,zIndex:ws.zIndex,position:ws.position}:null,panel:panel?{rect:{x:pr.x,y:pr.y,width:pr.width,height:pr.height},display:ps.display,visibility:ps.visibility,opacity:ps.opacity,overflow:ps.overflow}:null,hitAtWrapCenter:point?{tag:point.tagName,id:point.id,className:String(point.className||'').slice(0,160)}:null};
        }
        return {marker:document.documentElement.getAttribute('data-hls-downloader-extension'),activationMarkerLimitation:'The content script sets marker 1 both before awaiting activation and after UI initialization; marker 1 alone does not prove activation completed.',uiHost,labels,resourceIds,moreButtons,panelActions,panelResources,videos,mediaOwnership:window.mediaOwnership||[],runtimeErrors:window.__hlsQaRuntimeErrors||[]};
        """
    )


def _overlay_state(driver) -> dict:
    """Collect extension UI from every frame, including cross-origin frames."""
    frames: list[dict] = []
    driver.switch_to.default_content()

    def visit(path: list[int]) -> None:
        state = _current_frame_overlay_state(driver)
        state["framePath"] = list(path)
        frames.append(state)
        children = driver.find_elements(By.TAG_NAME, "iframe")
        for index, child in enumerate(children):
            try:
                driver.switch_to.frame(child)
                visit([*path, index])
            finally:
                driver.switch_to.parent_frame()

    visit([])
    driver.switch_to.default_content()
    return {
        "marker": frames[0].get("marker") if frames else None,
        "frameMarkers": [item.get("marker") for item in frames],
        "labels": [label for item in frames for label in item.get("labels", [])],
        "resourceIds": [value for item in frames for value in item.get("resourceIds", [])],
        "moreButtons": [value for item in frames for value in item.get("moreButtons", [])],
        "panelActions": [value for item in frames for value in item.get("panelActions", [])],
        "videos": [video for item in frames for video in item.get("videos", [])],
        "frameStates": frames,
    }


def _resource_id(url: str) -> str:
    """Mirror the extension's two 64-bit FNV passes for an ASCII smoke URL."""
    def fnv64(value: str, offset: int) -> int:
        result = offset
        for character in value:
            result ^= ord(character)
            result = (result * 1_099_511_628_211) & ((1 << 64) - 1)
        return result

    forward = fnv64(url, 14_695_981_039_346_656_037)
    reverse = fnv64(url[::-1], 7_809_847_782_465_536_322)
    return f"{forward:016x}{reverse:016x}"


def _open_first_media_actions(driver) -> bool:
    return bool(driver.execute_script(
        """
        const roots=[]; const seen=new Set();
        const visit=(root) => {
          if (!root || seen.has(root)) return; seen.add(root); roots.push(root);
          root.querySelectorAll('*').forEach(element => { if (element.shadowRoot) visit(element.shadowRoot); });
        };
        visit(document);
        const button=roots.map(root => root.querySelector('button.video-more')).find(Boolean);
        if (!button) return false;
        button.click();
        return true;
        """
    ))


def _browser_errors(driver, fixture_origin: str) -> list[str]:
    try:
        return [
            str(item.get("message") or "")
            for item in driver.get_log("browser")
            if str(item.get("level") or "").upper() in {"SEVERE", "WARNING"}
            and any(marker in str(item.get("message") or "") for marker in (fixture_origin, "chrome-extension://", "Uncaught"))
        ]
    except Exception:
        return []


def _check_media_geometry(driver) -> dict:
    wait = WebDriverWait(driver, 5, poll_frequency=0.05)
    state_script = """
        const button=document.querySelector('hls-downloader-media-panel')?.shadowRoot?.querySelector('.video-download');
        return button ? {left:button.getBoundingClientRect().left,id:button.dataset.resourceId} : null;
    """
    initial = driver.execute_script(state_script)
    # CSSOM edits do not mutate DOM attributes. The clipped ancestor resizes
    # while the video retains its fixed size and remains partly intersecting.
    driver.execute_script("window.geometryRoot.querySelector('style').sheet.cssRules[0].style.width='400px'")
    clipped = wait.until(lambda d: (value := d.execute_script(state_script))
                         and value['left'] < initial['left'] - 200 and value)
    driver.execute_script("window.geometryRoot.querySelector('#primary').hidden=true")
    wait.until(lambda d: d.execute_script(state_script) is None)
    driver.execute_script("window.geometryRoot.querySelector('#primary').hidden=false")
    wait.until(lambda d: d.execute_script(state_script))
    # A slot change must replace the old clipping/visibility dependencies.
    driver.execute_script("document.querySelector('video').slot='secondary'")
    wait.until(lambda d: d.execute_script(state_script))
    driver.execute_script("window.geometryRoot.querySelector('#secondary').style.opacity='0'")
    wait.until(lambda d: d.execute_script(state_script) is None)
    driver.execute_script("window.geometryRoot.querySelector('#secondary').style.opacity='1'")
    restored = wait.until(lambda d: d.execute_script(state_script))
    if restored['id'] != initial['id']:
        raise AssertionError(f'geometry: slot change selected a different resource: {restored}')
    driver.execute_async_script("""
        const done=arguments[arguments.length-1], host=window.geometryRoot.host;
        const container=document.createElement('div'); host.replaceWith(container); container.append(host);
        window.geometryContainer=container;
        requestAnimationFrame(()=>requestAnimationFrame(()=>done(true)));
    """)
    driver.execute_script("window.geometryContainer.style.opacity='0'")
    wait.until(lambda d: d.execute_script(state_script) is None)
    driver.execute_script("window.geometryContainer.style.opacity='1'")
    wait.until(lambda d: d.execute_script(state_script))
    # Unrelated live/chat-style churn must leave the actionable button intact.
    stable = driver.execute_async_script("""
        const done=arguments[arguments.length-1];
        const root=document.querySelector('hls-downloader-media-panel').shadowRoot;
        const original=root.querySelector('.video-download');
        const noise=document.createElement('aside'); document.body.append(noise);
        for(let i=0;i<250;i++) noise.append(document.createElement('span'));
        requestAnimationFrame(()=>{
          for(let n=0;n<6;n++) for(const node of noise.children) {
            node.className='message-'+n; node.style.color=n%2 ? 'red' : 'blue';
          }
          requestAnimationFrame(()=>requestAnimationFrame(()=>{
            const stable=root.querySelector('.video-download')===original;
            noise.remove(); done(stable);
          }));
        });
    """)
    if not stable:
        raise AssertionError('geometry: unrelated attribute churn replaced the active button')
    return {'initial': initial, 'clipped': clipped, 'restored': restored,
            'slotVisibility': True, 'reparentedShadowHost': True,
            'unrelatedAttributeChanges': 3000, 'buttonStable': stable}


def run(
    extension: Path,
    *,
    browser_name: str,
    addon: Path | None,
    headed: bool,
    ffmpeg: str,
    driver_path: Path | None = None,
    binary_path: Path | None = None,
    modes: list[str] | None = None,
) -> list[dict]:
    if browser_name == "edge" and not (extension / "manifest.json").is_file():
        raise RuntimeError(f"Chromium 扩展未构建: {extension}")
    if browser_name == "firefox" and addon is not None and not addon.is_file():
        raise RuntimeError(f"Firefox 临时扩展包不存在: {addon}")
    if browser_name == "firefox" and addon is None and not (extension / "manifest.json").is_file():
        raise RuntimeError(f"Firefox 扩展未构建: {extension}")
    temp_root = Path(__file__).resolve().parents[2] / '.tool-cache' / 'test-tmp'
    temp_root.mkdir(parents=True, exist_ok=True)
    with browser_workspace(temp_root) as (root, cleanup):
        media_root = root / "site"
        media_root.mkdir()
        _make_media(media_root, ffmpeg)
        resolved_addon = addon
        if browser_name == "firefox" and resolved_addon is None:
            resolved_addon = root / "hls-downloader-smoke.xpi"
            with zipfile.ZipFile(resolved_addon, "w", compression=zipfile.ZIP_DEFLATED) as archive:
                for path in sorted(extension.rglob("*")):
                    if path.is_file():
                        archive.write(path, path.relative_to(extension).as_posix())
        handler = functools.partial(QuietStaticHandler, directory=str(media_root))
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        results: list[dict] = []
        driver = None
        try:
            if browser_name == "edge":
                options = EdgeOptions()
                options.binary_location = str(binary_path or _find_edge())
                options.add_argument("--disable-features=DisableLoadExtensionCommandLineSwitch")
                options.add_argument(f"--disable-extensions-except={extension}")
                options.add_argument(f"--load-extension={extension}")
                options.add_argument("--autoplay-policy=no-user-gesture-required")
                options.add_argument("--no-first-run")
                options.add_argument("--disable-default-apps")
                options.add_argument("--window-size=1280,800")
                options.set_capability("goog:loggingPrefs", {"browser": "ALL"})
                if not headed:
                    options.add_argument("--headless=new")
                service_env = {**os.environ, 'TEMP': str(root), 'TMP': str(root)}
                service = EdgeService(executable_path=str(driver_path) if driver_path else None, env=service_env)
                driver = webdriver.Edge(service=service, options=options)
            else:
                options = FirefoxOptions()
                options.binary_location = str(binary_path or _find_firefox())
                options.set_preference("media.autoplay.default", 0)
                options.set_preference("media.autoplay.blocking_policy", 0)
                options.set_preference("browser.shell.checkDefaultBrowser", False)
                options.set_preference('browser.aboutwelcome.enabled', False)
                options.set_preference('browser.newtabpage.activity-stream.asrouter.providers.onboarding', '{"id":"onboarding","type":"local","localProvider":"OnboardingMessageProvider","enabled":false}')
                options.set_preference('browser.newtabpage.activity-stream.asrouter.providers.messaging-experiments', '{"id":"messaging-experiments","type":"remote-experiments","enabled":false}')
                if not headed:
                    options.add_argument("-headless")
                service = FirefoxService(executable_path=str(driver_path)) if driver_path else FirefoxService()
                driver = webdriver.Firefox(service=service, options=options)
                driver.install_addon(str(resolved_addon), temporary=True)
            for mode in modes or MEDIA_MODES:
                driver.get(f"http://127.0.0.1:{server.server_port}/index.html?mode={mode}")
                if mode == "empty-video-src":
                    time.sleep(0.7)
                    initial = _overlay_state(driver)
                    if initial.get("labels"):
                        raise AssertionError(f"{mode}: 空 src 被误识别为页面下载资源: {initial}")
                deadline = time.monotonic() + 15
                state: dict = {}
                while time.monotonic() < deadline:
                    state = _overlay_state(driver)
                    expected = 2 if mode in {"multi-mse", "multi-dash-mse", "multi-worker"} else 1
                    playing = sum(not item.get("paused") and float(item.get("currentTime") or 0) > 0 for item in state.get("videos", [])) == expected
                    expected_player = "main" if mode == "ad-direct" else "spa-two" if mode == "spa" else ""
                    main_ready = not expected_player or any(
                        f"player={expected_player}" in str(item.get("src") or "")
                        for item in state.get("videos", [])
                    )
                    expected_frames = 2 if mode in {"iframe", "cross-iframe", "srcdoc"} else 1
                    frames_ready = state.get("frameMarkers", []).count("1") == expected_frames
                    if state.get("marker") == "1" and frames_ready and playing and main_ready:
                        break
                    time.sleep(0.2)
                # The LL-HLS fixture has no ENDLIST, so its one-click control records a live stream.
                primary_label = '录制直播' if mode == 'll-hls-mse' else '下载视频'
                # Each player exposes its control only while hovered. Record the
                # successive hovers instead of expecting simultaneous buttons.
                hovered = []
                for frame in state.get('frameStates', []):
                    driver.switch_to.default_content()
                    for index in frame['framePath']:
                        driver.switch_to.frame(driver.find_elements(By.TAG_NAME, 'iframe')[index])
                    for video in _media_videos(driver):
                        _hover_video(driver, video)
                        hover_deadline = time.monotonic() + 10
                        while True:
                            sample = _current_frame_overlay_state(driver)
                            if sample['labels'] == [primary_label] or mode == 'dash-unknown-mse':
                                break
                            if time.monotonic() >= hover_deadline:
                                raise AssertionError(f'{mode}: hovered player has no unique control: {sample}')
                            time.sleep(.1)
                        hovered.append(sample)
                driver.switch_to.default_content()
                state['hoveredPlayers'] = hovered
                for key in ('labels', 'resourceIds', 'moreButtons'):
                    state[key] = [value for sample in hovered for value in sample[key]]
                state["mode"] = mode
                state["browserErrors"] = _browser_errors(driver, f"http://127.0.0.1:{server.server_port}")
                if state.get("marker") != "1":
                    raise AssertionError(f"{mode}: content script 未就绪: {state}")
                expected_frames = 2 if mode in {"iframe", "cross-iframe", "srcdoc"} else 1
                if state.get("frameMarkers", []).count("1") != expected_frames:
                    raise AssertionError(f"{mode}: 子 frame content script 未就绪: {state}")
                if state.get("browserErrors"):
                    raise AssertionError(f"{mode}: 页面或扩展产生浏览器错误: {state}")
                expected = 2 if mode in {"multi-mse", "multi-dash-mse", "multi-worker"} else 1
                if sum(float(item.get("currentTime") or 0) > 0 for item in state.get("videos", [])) != expected:
                    raise AssertionError(f"{mode}: 视频没有开始播放: {state}")
                if mode == "dash-unknown-mse":
                    time.sleep(1)
                    state = _overlay_state(driver)
                    if "下载视频" in state.get("labels", []) or any(state.get("resourceIds", [])):
                        raise AssertionError(f"{mode}: 无关清单被误绑定到播放器: {state}")
                    results.append({**state, "mode": mode, "passed": True})
                    continue
                if primary_label not in state.get("labels", []):
                    raise AssertionError(f"{mode}: 当前播放器没有得到唯一一键资源: {state}")
                if mode in {'dual-source','srcdoc'}:
                    if state.get('resourceIds') != [_resource_id(state['videos'][0]['src'])]:
                        raise AssertionError(f'{mode}: 按钮未绑定浏览器当前选定的资源: {state}')
                if mode == 'mse-encrypted':
                    encrypted_url = f'http://127.0.0.1:{server.server_port}/encrypted.mp4'
                    if state.get('resourceIds') != [_resource_id(encrypted_url)]:
                        raise AssertionError(f'{mode}: 解密输出未匹配其实际响应: {state}')
                    ownership = state['frameStates'][0]['mediaOwnership']
                    if any(item['purpose'] == 'download' for item in ownership):
                        raise AssertionError(f'{mode}: 解密结果被误标记为可原样重放的下载: {ownership}')
                if mode == "geometry":
                    state['geometry'] = _check_media_geometry(driver)
                if mode == "direct":
                    if not state.get("moreButtons"):
                        raise AssertionError(f"{mode}: 单资源播放器没有显示投屏/推送更多操作入口: {state}")
                    if not _open_first_media_actions(driver):
                        raise AssertionError(f"{mode}: 无法打开单资源播放器的投屏/推送操作面板: {state}")
                    action_deadline = time.monotonic() + 5
                    while time.monotonic() < action_deadline:
                        state = _overlay_state(driver)
                        if {"投屏", "TVBox"}.issubset(set(state.get("panelActions", []))):
                            break
                        time.sleep(0.1)
                    if not {"投屏", "TVBox"}.issubset(set(state.get("panelActions", []))):
                        raise AssertionError(f"{mode}: 投屏/推送链接操作没有出现在资源面板: {state}")
                    driver.execute_script("window.detachedTestVideo=document.querySelector('video'); window.detachedTestVideo.remove();")
                    deadline = time.monotonic() + 5
                    while time.monotonic() < deadline and _overlay_state(driver).get('labels'):
                        time.sleep(0.1)
                    if _overlay_state(driver).get('labels'):
                        raise AssertionError(f"{mode}: 播放器移除后旧悬浮按钮仍显示")
                    driver.execute_async_script("""
                        const done=arguments[arguments.length-1];
                        document.querySelector('#mount').append(window.detachedTestVideo);
                        window.detachedTestVideo.play().then(()=>done(true), error=>done(String(error)));
                    """)
                    ActionChains(driver).move_to_element(_media_videos(driver)[0]).perform()
                    deadline = time.monotonic() + 5
                    while time.monotonic() < deadline:
                        restored = _overlay_state(driver)
                        if restored.get('labels') == ['下载视频']:
                            break
                        time.sleep(0.1)
                    if restored.get('labels') != ['下载视频']:
                        raise AssertionError(f"{mode}: 同一播放器重新挂载后未恢复唯一入口: {restored}")
                    state['removeAndReattach'] = True
                    if browser_name == 'firefox':
                        driver.install_addon(str(resolved_addon), temporary=True)
                        driver.refresh()
                        deadline = time.monotonic() + 10
                        while not driver.execute_script("return Boolean(document.querySelector('hls-downloader-media-panel')?.shadowRoot?.querySelector('.wrap'))"):
                            if time.monotonic() >= deadline:
                                raise AssertionError('Reloaded extension did not initialize its player UI')
                            time.sleep(.1)
                        ActionChains(driver).move_to_element(driver.find_element('tag name', 'h1')).perform()
                        ActionChains(driver).move_to_element(_media_videos(driver)[0]).perform()
                        deadline = time.monotonic() + 10
                        while time.monotonic() < deadline:
                            reloaded = _overlay_state(driver)
                            if reloaded.get('labels') == ['下载视频']:
                                break
                            time.sleep(0.1)
                        hosts = driver.execute_script("return document.querySelectorAll('hls-downloader-media-panel').length")
                        if reloaded.get('labels') != ['下载视频'] or hosts != 1:
                            raise AssertionError(f"{mode}: 插件替换并刷新后出现重复或缺失入口: hosts={hosts}, state={reloaded}")
                        state['addonReplacementWithPageReload'] = True
                if mode == "ad-direct":
                    main_url = next((item["src"] for item in state["videos"] if "player=main" in item.get("src", "")), "")
                    if state.get("resourceIds") != [_resource_id(main_url)]:
                        raise AssertionError(f"{mode}: 广告切主片后按钮仍绑定错误资源: {state}")
                if mode == "spa":
                    main_url = next((item["src"] for item in state["videos"] if "player=spa-two" in item.get("src", "")), "")
                    if state.get("resourceIds") != [_resource_id(main_url)]:
                        raise AssertionError(f"{mode}: pushState 后按钮仍绑定旧资源: {state}")
                if mode in {"multi-mse", "multi-dash-mse", "multi-worker"}:
                    resource_ids = [value for value in state.get("resourceIds", []) if value]
                    if len(resource_ids) != 2 or len(set(resource_ids)) != 2:
                        raise AssertionError(f"{mode}: 两个播放器没有绑定两个不同资源: {state}")
                if mode in {"dash-low-mse", "multi-dash-mse"}:
                    expected_ids = [_resource_id(item['manifest']) for item in state['videos']]
                    if sorted(state.get('resourceIds', [])) != sorted(expected_ids):
                        raise AssertionError(f"{mode}: 低画质播放或同目录双播放器匹配了错误清单: {state}")
                if mode == "multi-dash-mse":
                    panels = []
                    for video in state['videos']:
                        resource_id = _resource_id(video['manifest'])
                        player = next(item for item in _media_videos(driver)
                                      if driver.execute_script('return arguments[0].dataset.manifest', item) == video['manifest'])
                        ActionChains(driver).move_to_element(player).perform()
                        deadline = time.monotonic() + 5
                        while resource_id not in _current_frame_overlay_state(driver)['resourceIds']:
                            if time.monotonic() >= deadline:
                                raise AssertionError(f'{mode}: hovered player did not select {resource_id}')
                            time.sleep(.1)
                        opened = driver.execute_script("""
                            const root=document.querySelector('hls-downloader-media-panel')?.shadowRoot;
                            const button=[...root.querySelectorAll('.video-download')]
                                .find(item=>item.dataset.resourceId===arguments[0]);
                            const more=button?.closest('.video-action-group')?.querySelector('.video-more');
                            if (!more) return false;
                            more.click(); return true;
                        """, resource_id)
                        if not opened:
                            raise AssertionError(f"{mode}: 无法打开指定播放器的资源面板: {resource_id}")
                        deadline = time.monotonic() + 5
                        locations = []
                        expected_leaf = urlsplit(video['manifest']).path.rsplit('/', 1)[-1]
                        while time.monotonic() < deadline:
                            locations = driver.execute_script("""
                                const root=document.querySelector('hls-downloader-media-panel')?.shadowRoot;
                                return [...root.querySelectorAll('.list .resource-url')].map(item=>item.textContent);
                            """)
                            if len(locations) == 1 and locations[0].endswith('/' + expected_leaf):
                                break
                            time.sleep(0.1)
                        if len(locations) != 1 or not locations[0].endswith('/' + expected_leaf):
                            raise AssertionError(f"{mode}: 展开面板未沿用指定播放器的清单: {locations}, expected {expected_leaf}")
                        panels.append({'resourceId': resource_id, 'locations': locations})
                    state['playerPanels'] = panels
                results.append({**state, "mode": mode, "passed": True})
        finally:
            if driver is not None:
                with contextlib.suppress(Exception):
                    driver.quit()
            server.shutdown()
            server.server_close()
            thread.join(timeout=5)
        if results:
            results[-1]["workspace_cleanup"] = cleanup
        return results


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--browser", choices=("edge", "firefox"), default="edge")
    parser.add_argument("--extension", type=Path, required=True, help="已打包候选/正式产物解压后的扩展目录")
    parser.add_argument("--addon", type=Path, help="Firefox 使用的 WXT zip/xpi")
    parser.add_argument("--headed", action="store_true")
    parser.add_argument("--ffmpeg", default=shutil.which("ffmpeg") or "ffmpeg")
    parser.add_argument("--driver", type=Path, help="可选的匹配版 WebDriver；省略时由 Selenium Manager 查找")
    parser.add_argument("--browser-binary", type=Path, help="可选的浏览器可执行文件路径")
    parser.add_argument("--mode", action="append", choices=MEDIA_MODES, help="只执行指定媒体场景；可重复指定")
    parser.add_argument("--report", type=Path)
    arguments = parser.parse_args()
    extension = arguments.extension.resolve()
    identity = {}
    if arguments.report and (runtime := os.environ.get("HLS_TEST_RUNTIME")):
        if arguments.addon:
            parser.error("--addon cannot be used with hosted candidate media evidence")
        manifest = arguments.report.parent / "candidate" / "ARTIFACT-MANIFEST.json"
        identity = candidate_media_identity(manifest, Path(runtime), extension, arguments.browser)
    results = run(
        extension,
        browser_name=arguments.browser,
        modes=arguments.mode,
        addon=arguments.addon.resolve() if arguments.addon else None,
        headed=arguments.headed,
        ffmpeg=arguments.ffmpeg,
        driver_path=arguments.driver.resolve() if arguments.driver else None,
        binary_path=arguments.browser_binary.resolve() if arguments.browser_binary else None,
    )
    report = {"passed": True, "browser": arguments.browser, "cases": results, **identity}
    text = json.dumps(report, ensure_ascii=False, indent=2)
    if arguments.report:
        arguments.report.write_text(text, encoding="utf-8")
    print(text)


if __name__ == "__main__":
    main()
