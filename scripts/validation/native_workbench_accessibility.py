"""UIA actions shared by native acceptance and scaled-layout checks."""
from __future__ import annotations

import ctypes
from ctypes import wintypes
import os
import time


def wait(check, timeout=15):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(0.05)
    raise TimeoutError('native accessibility condition not reached')


def in_bounds(rectangle, bounds):
    return (bounds.left <= rectangle.left < rectangle.right <= bounds.right
            and bounds.top <= rectangle.top < rectangle.bottom <= bounds.bottom)


def _client_screen_rect(hwnd):
    if os.name != 'nt' or not isinstance(hwnd, int) or hwnd <= 0:
        return None
    user = ctypes.WinDLL('user32', use_last_error=True)
    user.GetClientRect.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.RECT)]
    user.ClientToScreen.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.POINT)]
    client = wintypes.RECT()
    origin = wintypes.POINT(0, 0)
    if not user.GetClientRect(hwnd, ctypes.byref(client)):
        return None
    if not user.ClientToScreen(hwnd, ctypes.byref(origin)):
        return None
    return wintypes.RECT(
        origin.x,
        origin.y,
        origin.x + (client.right - client.left),
        origin.y + (client.bottom - client.top),
    )


def wait_window_layout(window, bounds, timeout=10):
    """Wait for AccessKit to publish the resized client geometry before probing controls."""
    expected = _client_screen_rect(getattr(window, 'handle', None))
    if expected is None:
        return

    def synced():
        rect = window.rectangle()
        return (abs(rect.left - expected.left) <= 4
                and abs(rect.top - expected.top) <= 4
                and abs(rect.right - expected.right) <= 4
                and abs(rect.bottom - expected.bottom) <= 4)

    wait(synced, timeout)


def visible_button(window, name, bounds=None):
    for button in window.descendants(control_type='Button'):
        if button.element_info.name != name:
            continue
        if not (button.is_visible() and button.is_enabled()):
            continue
        if bounds is not None and not in_bounds(button.rectangle(), bounds):
            continue
        return button
    return None


MORE_MENU = '更多'
# Present in the R4 toolbar at every supported window width.
TOOLBAR_ACTIONS = ('新建下载', MORE_MENU)
# Reached through the "更多" menu; the R4 toolbar has no direct buttons for them.
MENU_ACTIONS = ('导入任务…', '导出全部任务…', '设置… (Ctrl+,)')
# Entries that are enabled whenever the menu is open and disabled while it is closed. They span the
# menu from top to bottom, so at least one is exposed at any scroll position.
_MENU_PROBES = ('批量添加', '导入 cURL', '抓站项目…', 'ZIP 预览…', '导入任务…', '导出全部任务…', '导出所选任务…',
                '管理队列…', '投屏到电视', '设置… (Ctrl+,)')


def _enabled_button(window, name):
    for button in window.descendants(control_type='Button'):
        if button.element_info.name == name and button.is_enabled():
            return button
    return None


def more_menu_is_open(window):
    return any(button.element_info.name in _MENU_PROBES and button.is_enabled()
               for button in window.descendants(control_type='Button'))


def open_more_menu(window, bounds=None):
    if not more_menu_is_open(window):
        wait(lambda: visible_button(window, MORE_MENU, bounds), 10).invoke()
        wait(lambda: more_menu_is_open(window), 10)


def close_more_menu(window, bounds=None):
    if more_menu_is_open(window):
        wait(lambda: visible_button(window, MORE_MENU, bounds), 10).invoke()
        wait(lambda: not more_menu_is_open(window), 10)


def _menu_entries(window):
    return [(button.element_info.name, button.rectangle()) for button in window.descendants(control_type='Button')
            if button.is_enabled() and button.is_visible()]


def _scroll_menu(window, wheel_dist):
    from pywinauto import mouse
    # Wheel over the middle exposed entry: the first and last ones may be clipped by the menu edge,
    # so their centres can lie outside the menu.
    rects = sorted((rect for _, rect in _menu_entries(window) if rect.width() > 100), key=lambda rect: rect.top)
    if not rects:
        return
    anchor = rects[len(rects) // 2]
    mouse.scroll(coords=((anchor.left + anchor.right) // 2, (anchor.top + anchor.bottom) // 2), wheel_dist=wheel_dist)


def _find_menu_item(window, name, bounds=None):
    """Return (entry, scrolled). A window shorter than the menu scrolls it; entries below the fold
    are absent from the accessibility tree until the menu is scrolled to them. The menu
    keeps its scroll position between openings, so the search scrolls down first, then back up."""
    open_more_menu(window, bounds)

    def reached():
        # An entry cut off by the menu edge is exposed with its full rectangle; keep scrolling
        # until it is entirely inside the window.
        button = _enabled_button(window, name)
        return button if button is not None and (bounds is None or in_bounds(button.rectangle(), bounds)) else None
    try:
        return wait(reached, 3), False
    except TimeoutError:
        pass
    seen = []
    for step in range(24):
        seen.append([(entry, rect.top, rect.bottom) for entry, rect in _menu_entries(window)])
        _scroll_menu(window, -2 if step < 12 else 2)
        try:
            return wait(reached, 1), True
        except TimeoutError:
            continue
    raise TimeoutError(f'menu entry {name!r} not reached by scrolling; entries seen: {seen[0]} ... {seen[-1]}')


def menu_item(window, name, bounds=None):
    """Open the "更多" menu and return one enabled entry. Invoking the entry closes the menu."""
    return _find_menu_item(window, name, bounds)[0]


def toolbar_layout(window, bounds):
    """Check that each action is reachable and stays within the native window."""
    wait_window_layout(window, bounds)
    locations = {}
    for name in TOOLBAR_ACTIONS:
        wait(lambda: visible_button(window, name, bounds), 10)
        locations[name] = 'toolbar'
    try:
        for name in MENU_ACTIONS:
            button, scrolled = _find_menu_item(window, name, bounds)
            assert in_bounds(button.rectangle(), bounds), (name, bounds, button.rectangle())
            locations[name] = 'more-menu-scrolled' if scrolled else 'more-menu'
            # Reopen for the next entry so every lookup starts from the unscrolled menu.
            close_more_menu(window, bounds)
    finally:
        close_more_menu(window, bounds)
    return locations


def select_tab(tab):
    """Use SelectionItem for current tabs and Invoke for older candidate packages."""
    from pywinauto.uia_defines import NoPatternInterfaceError
    try:
        tab.select()
    except NoPatternInterfaceError:
        tab.invoke()
