"""Controls for native workbench observation used by packaged acceptance."""
from pathlib import Path
from types import SimpleNamespace
import sys
import unittest
from unittest.mock import MagicMock, patch

try:
    import psutil  # noqa: F401
except ModuleNotFoundError:
    sys.modules["psutil"] = MagicMock()

import native_workbench_accessibility as a11y
import smoke_v7_portable_app as portable


class NativeWorkbenchUiTests(unittest.TestCase):
    def setUp(self):
        self.root = Path("/candidate")
        self.desktop = MagicMock()
        self.window = MagicMock()
        self.desktop.return_value.windows.return_value = [self.window]
        self.window.descendants.return_value = [
            SimpleNamespace(element_info=SimpleNamespace(name="下载引擎已连接")),
            SimpleNamespace(element_info=SimpleNamespace(name="portable-validation.bin 已完成")),
        ]
        self.window.rectangle.return_value = SimpleNamespace(left=10, top=20, right=810, bottom=620)
        self.window.is_visible.return_value = True
        self.window.window_text.return_value = "HLS Downloader 10.1.0"
        self.modules = patch.dict(sys.modules, {"pywinauto": SimpleNamespace(Desktop=self.desktop)})
        self.processes = patch.object(portable, "runtime_processes", return_value=[
            {"pid": 1, "name": "HLSDownloaderEngine.exe"},
            {"pid": 2, "name": "HLSDownloaderPresenter.exe"},
        ])
        self.modules.start()
        self.processes.start()
        self.addCleanup(self.modules.stop)
        self.addCleanup(self.processes.stop)

    def test_observes_native_presenter_window_and_real_connection_label(self):
        state = portable.workbench_state(self.root)
        self.assertTrue(state["showing"])
        self.assertTrue(state["connected"])
        self.assertEqual(state["bounds"], [10, 20, 810, 620])
        self.desktop.assert_called_once_with(backend="uia")
        self.desktop.return_value.windows.assert_called_once_with(
            process=2, visible_only=True)
        portable.runtime_processes.assert_called_once_with(self.root)

    def test_accepts_unversioned_workbench_title(self):
        self.window.window_text.return_value = "HLS Downloader"
        state = portable.workbench_state(self.root)
        self.assertTrue(state["showing"])
        self.assertTrue(state["connected"])

    def test_ignores_non_workbench_presenter_windows(self):
        confirm = MagicMock()
        confirm.window_text.return_value = "确认下载"
        self.desktop.return_value.windows.return_value = [confirm, self.window]
        state = portable.workbench_state(self.root)
        self.assertTrue(state["showing"])
        self.assertTrue(state["connected"])

    def test_missing_window_is_not_reported_as_connected(self):
        self.desktop.return_value.windows.return_value = []
        self.assertEqual(portable.workbench_state(self.root),
                         {"showing": False, "connected": False, "names": []})

    def test_disconnected_label_does_not_pass_connection_check(self):
        self.window.descendants.return_value = [
            SimpleNamespace(element_info=SimpleNamespace(name="正在连接下载引擎…"))]
        self.assertFalse(portable.workbench_state(self.root)["connected"])

    def test_ambiguous_windows_fail_closed(self):
        second = MagicMock()
        second.window_text.return_value = "HLS Downloader 10.1.0"
        self.desktop.return_value.windows.return_value = [self.window, second]
        with self.assertRaisesRegex(RuntimeError, "Multiple native workbench"):
            portable.workbench_state(self.root)

    def test_screenshot_uses_native_window_capture(self):
        def save(output, format):
            self.assertEqual(format, "PNG")
            output.write(b"native screenshot fixture")
        self.window.capture_as_image.return_value.save.side_effect = save
        self.assertEqual(portable.workbench_capture(self.root), b"native screenshot fixture")

    def test_missing_window_cannot_produce_screenshot_evidence(self):
        self.desktop.return_value.windows.return_value = []
        with self.assertRaisesRegex(RuntimeError, "not visible"):
            portable.workbench_capture(self.root)


class _FakeButton:
    def __init__(self, name, rect, visible=True, enabled=True, on_invoke=None):
        self.element_info = SimpleNamespace(name=name)
        self._rect = rect
        self._visible = visible
        self._enabled = enabled
        self._on_invoke = on_invoke
        self.invokes = 0

    def is_visible(self):
        return self._visible

    def is_enabled(self):
        return self._enabled

    def rectangle(self):
        return self._rect

    def invoke(self):
        self.invokes += 1
        if self._on_invoke is not None:
            self._on_invoke()


class NativeWorkbenchAccessibilityTests(unittest.TestCase):
    def _rect(self, left, top, right, bottom):
        return SimpleNamespace(left=left, top=top, right=right, bottom=bottom)

    def _workbench(self, width, menu_rects, state, below_fold=()):
        def toggle_menu():
            state["open"] = not state["open"]
            state["scrolled"] = False

        def descendants(control_type=None):
            items = [
                _FakeButton("新建下载", self._rect(width - 400, 45, width - 300, 73)),
                _FakeButton("更多", self._rect(width - 260, 45, width - 232, 73), on_invoke=toggle_menu),
            ]
            if width >= 1100:
                items.extend([
                    _FakeButton("批量添加", self._rect(220, 74, 305, 98)),
                    _FakeButton("导入 cURL", self._rect(310, 74, 405, 98)),
                ])
            if state["open"]:
                # The closed menu is hidden, so its entries leave the accessibility tree,
                # as do entries below the fold of a menu that has not been scrolled.
                items += [_FakeButton(name, rect) for name, rect in menu_rects.items()
                          if state.get("scrolled") or name not in below_fold]
            return items

        return SimpleNamespace(descendants=descendants)

    def _menu(self, left):
        return {
            "批量添加": self._rect(left, 80, left + 240, 110),
            "导入任务…": self._rect(left, 230, left + 240, 260),
            "导出全部任务…": self._rect(left, 261, left + 240, 291),
            "设置… (Ctrl+,)": self._rect(left, 420, left + 240, 450),
        }

    def test_toolbar_layout_reaches_menu_actions_and_closes_menu(self):
        state = {"open": False}
        window = self._workbench(1400, self._menu(900), state)
        self.assertFalse(a11y.more_menu_is_open(window))
        locations = a11y.toolbar_layout(window, self._rect(0, 0, 1400, 820))
        self.assertEqual(locations, {
            "新建下载": "toolbar",
            "更多": "toolbar",
            "导入任务…": "more-menu",
            "导出全部任务…": "more-menu",
            "设置… (Ctrl+,)": "more-menu",
        })
        self.assertFalse(state["open"])

    def test_toolbar_layout_scrolls_short_window_menu_to_entries_below_the_fold(self):
        state = {"open": False}
        window = self._workbench(620, self._menu(120), state, below_fold=("设置… (Ctrl+,)",))

        def scroll(_window, _wheel_dist):
            state["scrolled"] = True

        with patch.object(a11y, "_scroll_menu", side_effect=scroll) as scrolled, \
                patch.object(a11y.time, "sleep"):
            locations = a11y.toolbar_layout(window, self._rect(0, 0, 620, 480))
        scrolled.assert_called_once()
        self.assertEqual(locations["导出全部任务…"], "more-menu")
        self.assertEqual(locations["设置… (Ctrl+,)"], "more-menu-scrolled")
        self.assertFalse(state["open"])

    def test_toolbar_layout_rejects_menu_entry_outside_window(self):
        state = {"open": False}
        window = self._workbench(620, self._menu(420), state)
        def check_once(check, timeout=None):
            found = check()
            if not found:
                raise TimeoutError("not reached")
            return found

        with patch.object(a11y, "wait", side_effect=check_once), \
                patch.object(a11y, "wait_window_layout"), \
                patch.object(a11y, "_scroll_menu") as scrolled, \
                self.assertRaisesRegex(TimeoutError, "not reached by scrolling"):
            a11y.toolbar_layout(window, self._rect(0, 0, 620, 480))
        self.assertTrue(scrolled.called)
        self.assertFalse(state["open"])

    def test_menu_item_ignores_disabled_entries_of_a_closed_menu(self):
        state = {"open": False}

        def toggle_menu():
            state["open"] = not state["open"]

        def descendants(control_type=None):
            return [
                _FakeButton("更多", self._rect(700, 45, 728, 73), on_invoke=toggle_menu),
                _FakeButton("批量添加", self._rect(500, 80, 740, 110), enabled=state["open"]),
                _FakeButton("导入任务…", self._rect(500, 230, 740, 260), enabled=state["open"]),
            ]

        window = SimpleNamespace(descendants=descendants)
        self.assertEqual(a11y.menu_item(window, "导入任务…").element_info.name, "导入任务…")
        self.assertTrue(state["open"])

    def test_select_tab_prefers_selection_item_and_falls_back_to_invoke(self):
        class FakeNoPattern(Exception):
            pass

        with patch.dict(sys.modules, {
            "pywinauto": SimpleNamespace(),
            "pywinauto.uia_defines": SimpleNamespace(NoPatternInterfaceError=FakeNoPattern),
        }):
            current_tab = MagicMock()
            a11y.select_tab(current_tab)
            current_tab.select.assert_called_once_with()
            current_tab.invoke.assert_not_called()

            legacy_tab = MagicMock()
            legacy_tab.select.side_effect = FakeNoPattern("legacy tab")
            a11y.select_tab(legacy_tab)
            legacy_tab.select.assert_called_once_with()
            legacy_tab.invoke.assert_called_once_with()


if __name__ == "__main__":
    unittest.main()
