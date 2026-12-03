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


def toolbar_button(window, name, bounds=None):
    """Resolve an action, opening the narrow tools menu when necessary."""
    button = visible_button(window, name, bounds)
    if button is not None or name not in ('导入', '导出'):
        return button or wait(lambda: visible_button(window, name, bounds), 10), 'toolbar'
    menu_name = name + '任务'
    button = visible_button(window, menu_name, bounds)
    if button is not None:
        return button, 'tools-menu'
    wait(lambda: visible_button(window, '工具', bounds), 10).invoke()

    def resolved():
        menu_item = visible_button(window, menu_name, bounds)
        if menu_item is not None:
            return menu_item, 'tools-menu'
        direct = visible_button(window, name, bounds)
        if direct is not None:
            return direct, 'toolbar'
        return None

    button, location = wait(resolved, 10)
    if location == 'toolbar' and visible_button(window, '批量添加') is not None:
        wait(lambda: visible_button(window, '工具', bounds), 10).invoke()
        wait(lambda: visible_button(window, '批量添加') is None, 10)
    return button, location


def toolbar_layout(window, bounds):
    """Check that each action is reachable and stays within the native window."""
    wait_window_layout(window, bounds)
    locations = {}
    for name in ('新建', '设置', '工具', '导入', '导出'):
        button, location = toolbar_button(window, name, bounds)
        try:
            rectangle = button.rectangle()
            assert button.is_visible() and button.is_enabled() and in_bounds(rectangle, bounds), (
                name, location, bounds, rectangle)
            locations[name] = location
        finally:
            if location == 'tools-menu':
                wait(lambda: visible_button(window, '工具', bounds), 10).invoke()
                wait(lambda: visible_button(window, name + '任务') is None, 10)
    return locations


def select_tab(tab):
    """Use SelectionItem for current tabs and Invoke for older candidate packages."""
    from pywinauto.uia_defines import NoPatternInterfaceError
    try:
        tab.select()
    except NoPatternInterfaceError:
        tab.invoke()
