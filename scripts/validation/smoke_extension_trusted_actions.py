"""Check built content scripts with real browser events and a mocked IPC transport.

No extension is installed and no Native Host/Core is contacted.
"""
from __future__ import annotations

import argparse
import functools
import http.server
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading

from selenium import webdriver
from selenium.webdriver import ActionChains
from selenium.webdriver.edge.options import Options
from selenium.webdriver.edge.service import Service
from selenium.webdriver.common.keys import Keys
from selenium.webdriver.support.ui import WebDriverWait

from validation_workspace import test_tmp
from smoke_extension_tvbox_real import click_tvbox_action


BRIDGE = """
window.messages = [];
window.listeners = [];
const event = { addListener() {}, removeListener() {} };
window.chrome = {
  runtime: {
    id: 'trusted-actions-fixture',
    getURL: path => location.origin + '/' + path.replace(/^\\//, ''),
    onMessage: {
      addListener(fn) { window.listeners.push(fn) },
      removeListener(fn) { window.listeners = window.listeners.filter(item => item !== fn) },
    },
    async sendMessage(message) {
      window.messages.push(message);
      if (message.type === 'list') return [];
      if (message.type === 'subtitle-policy-get') return {ok: true, allowed: false, settings: {}};
      return {ok: false, error: 'fixture transport'};
    },
  },
  storage: { local: { async get() { return {tvboxConfigured: true} } }, onChanged: event },
};
window.emit = message => window.listeners.slice().forEach(fn => fn(message, {}, () => {}));
window.root = () => document.querySelector('hls-downloader-media-panel')?.shadowRoot;
window.actions = () => window.messages.filter(message =>
  ['download-now','download-batch','cast-to-device','push-to-tv','activate','intercept-download-link'].includes(message.type));
"""


def run(args):
    scripts = args.extension.resolve() / 'content-scripts'
    content = (scripts / 'content.js').read_text(encoding='utf-8')
    takeover = (scripts / 'takeover.js').read_text(encoding='utf-8')
    with tempfile.TemporaryDirectory(prefix='trusted-actions-', dir=test_tmp()) as directory:
        root = Path(directory)
        subprocess.run([args.ffmpeg, '-hide_banner', '-loglevel', 'error', '-f', 'lavfi',
                        '-i', 'color=c=black:s=640x360:d=3', '-c:v', 'libx264', '-an',
                        str(root / 'video.mp4')], check=True, capture_output=True)
        (root / 'index.html').write_text('''<!doctype html><link rel="icon" href="data:,"><style>body{margin:20px}
            video{width:640px;height:360px}</style><video src="video.mp4" autoplay muted loop></video>
            <a href="download.zip" download>Download file</a>''', encoding='utf-8')
        handler = functools.partial(http.server.SimpleHTTPRequestHandler, directory=str(root))
        server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        options = Options()
        options.page_load_strategy = 'eager'
        options.add_argument('--headless=new')
        options.add_argument('--no-first-run')
        options.add_argument('--disable-default-apps')
        options.add_argument('--autoplay-policy=no-user-gesture-required')
        options.add_argument('--window-size=1280,800')
        options.add_argument(f'--user-data-dir={root / "profile"}')
        os.environ['SE_AVOID_STATS'] = 'true'
        try:
            service = Service(executable_path=str(args.driver)) if args.driver else Service()
            with webdriver.Edge(options=options, service=service) as driver:
                driver.set_page_load_timeout(20)
                wait = WebDriverWait(driver, 10)

                def load():
                    driver.get(f'http://127.0.0.1:{server.server_port}/index.html')
                    driver.execute_script(BRIDGE)
                    driver.execute_script(content)
                    wait.until(lambda d: d.execute_script('return Boolean(root()?.querySelector(".wrap"))'))
                    ActionChains(driver).move_to_element(driver.find_element('tag name', 'video')).perform()
                    wait.until(lambda d: d.execute_script('return Boolean(root()?.querySelector(".video-download"))'))

                def action_count():
                    return driver.execute_script('return actions().length')

                load()
                driver.execute_script('emit({type:"open-media-panel"})')
                wait.until(lambda d: d.execute_script('return Boolean(root()?.querySelector(".item-actions .download"))'))
                attempted = driver.execute_script('''
                    const buttons = [...root().querySelectorAll(
                      '.video-download,.quality-pill,.hover-action,.item-actions button')];
                    buttons.forEach(button => {
                      button.disabled = false;
                      button.click();
                      button.dispatchEvent(new MouseEvent('click', {bubbles:true,composed:true}));
                    });
                    return buttons.length;
                ''')
                assert attempted >= 8, attempted
                assert action_count() == 0, driver.execute_script('return actions()')

                driver.execute_script('emit({type:"collect-page-links"})')
                wait.until(lambda d: d.execute_script('return Boolean(root()?.querySelector(".harvest-select-all"))'))
                driver.execute_script('''root().querySelector('.harvest-select-all').click();
                    const button=root().querySelector('.harvest-batch-btn');
                    button.disabled=false; button.click();''')
                assert action_count() == 0, driver.execute_script('return actions()')
                print(json.dumps({'synthetic_buttons_blocked': attempted, 'batch_blocked': True}), flush=True)

                load()
                driver.execute_script('emit({type:"open-media-panel"})')
                button = wait.until(lambda d: d.execute_script('return root()?.querySelector(".item-actions .download")'))
                button.click()
                wait.until(lambda d: action_count() == 1)
                assert driver.execute_script('return actions()[0].type') == 'download-now'
                print(json.dumps({'webdriver_download_allowed': True}), flush=True)

                assert click_tvbox_action(driver), 'TVBox action was not found'
                wait.until(lambda d: action_count() == 2)
                assert driver.execute_script('return actions()[1].type') == 'push-to-tv'
                print(json.dumps({'tvbox_acceptance_click_allowed': True}), flush=True)

                driver.get(f'http://127.0.0.1:{server.server_port}/index.html')
                driver.execute_script(BRIDGE)
                driver.execute_script(takeover)
                driver.execute_script("window.dispatchEvent(new KeyboardEvent('keydown',{key:'Insert',code:'Insert'}))")
                link = driver.find_element('tag name', 'a')
                # Record a trusted pointerdown without navigating to the download.
                ActionChains(driver).move_to_element(link).click_and_hold().release().perform()
                intents = driver.execute_script("return messages.filter(message => message.type === 'click-intent')")
                assert intents and not any(item.get('ctrlForce') for item in intents), intents
                driver.execute_script('messages.length=0')
                ActionChains(driver).key_down(Keys.INSERT).perform()
                driver.execute_script("window.dispatchEvent(new KeyboardEvent('keyup',{key:'Insert',code:'Insert'}))")
                link.click()
                intents = driver.execute_script("return messages.filter(message => message.type === 'click-intent')")
                assert intents and any(item.get('ctrlForce') for item in intents), intents
                ActionChains(driver).key_up(Keys.INSERT).perform()
                print(json.dumps({'synthetic_insert_blocked': True}), flush=True)
        finally:
            server.shutdown()
            server.server_close()


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--extension', type=Path, required=True)
    parser.add_argument('--ffmpeg', default='ffmpeg')
    parser.add_argument('--driver', type=Path)
    run(parser.parse_args())
