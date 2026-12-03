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

    def test_toolbar_layout_uses_direct_buttons_on_wide_window(self):
        bounds = self._rect(0, 0, 1400, 820)
        tools_invoked = []
        buttons = [
            _FakeButton("新建", self._rect(100, 50, 180, 86)),
            _FakeButton("导入", self._rect(1020, 50, 1060, 86)),
            _FakeButton("导出", self._rect(1070, 50, 1110, 86)),
            _FakeButton("工具", self._rect(1160, 50, 1200, 86), on_invoke=lambda: tools_invoked.append(1)),
            _FakeButton("设置", self._rect(1280, 50, 1320, 86)),
        ]
        window = SimpleNamespace(descendants=lambda control_type=None: buttons)
        locations = a11y.toolbar_layout(window, bounds)
        self.assertEqual(locations, {
            "新建": "toolbar",
            "设置": "toolbar",
            "工具": "toolbar",
            "导入": "toolbar",
            "导出": "toolbar",
        })
        self.assertEqual(tools_invoked, [])

    def test_toolbar_layout_opens_and_closes_tools_menu_on_narrow_window(self):
        bounds = self._rect(0, 0, 620, 480)
        state = {"open": False}

        def toggle_tools():
            state["open"] = not state["open"]

        def descendants(control_type=None):
            items = [
                _FakeButton("新建", self._rect(100, 50, 136, 86)),
                _FakeButton("工具", self._rect(510, 50, 546, 86), on_invoke=toggle_tools),
                _FakeButton("设置", self._rect(552, 50, 588, 86)),
                # A disabled menu item while closed must never satisfy toolbar_button.
                _FakeButton("导入任务", self._rect(360, 100, 560, 132), visible=True, enabled=state["open"]),
                _FakeButton("导出任务", self._rect(360, 134, 560, 166), visible=True, enabled=state["open"]),
            ]
            return items

        window = SimpleNamespace(descendants=descendants)
        locations = a11y.toolbar_layout(window, bounds)
        self.assertEqual(locations, {
            "新建": "toolbar",
            "设置": "toolbar",
            "工具": "toolbar",
            "导入": "tools-menu",
            "导出": "tools-menu",
        })
        self.assertFalse(state["open"])

    def test_toolbar_button_recovers_when_wide_layout_lands_after_opening_tools(self):
        bounds = self._rect(0, 0, 1400, 820)
        state = {"open": False, "wide": False}

        def toggle_tools():
            state["open"] = not state["open"]
            state["wide"] = True

        def descendants(control_type=None):
            items = [
                _FakeButton("工具", self._rect(1160, 50, 1200, 86), on_invoke=toggle_tools),
            ]
            if state["wide"]:
                items.append(_FakeButton("导入", self._rect(1020, 50, 1060, 86)))
            if state["open"]:
                items.append(_FakeButton("批量添加", self._rect(1100, 100, 1300, 132)))
            return items

        window = SimpleNamespace(descendants=descendants)
        button, location = a11y.toolbar_button(window, "导入", bounds)
        self.assertEqual(button.element_info.name, "导入")
        self.assertEqual(location, "toolbar")
        self.assertFalse(state["open"])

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
