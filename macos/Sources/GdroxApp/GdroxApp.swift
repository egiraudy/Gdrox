// Copyright 2026 The Gdrox Contributors
// SPDX-License-Identifier: Apache-2.0
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

import AppKit
import GdroxIPC
import SwiftUI

extension Notification.Name {
    static let gdroxOpenDashboard = Notification.Name("com.gdrox.app.openDashboard")
}

@MainActor
final class GdroxAppDelegate: NSObject, NSApplicationDelegate {
    func applicationWillFinishLaunching(_ notification: Notification) {
        // Before launch completes, so a click on a notification that launched the app is delivered.
        AttentionNotifier.shared.install()
        // Menu bar app: the Dock/Cmd+Tab icon appears only while the Dashboard is open. SwiftUI
        // doesn't call `onDisappear` when a `Window` scene closes, so watch the window itself.
        NSApp.setActivationPolicy(.accessory)
        let center = NotificationCenter.default
        center.addObserver(forName: NSWindow.didBecomeKeyNotification, object: nil, queue: .main) { note in
            guard Self.isDashboard(note.object) else { return }
            MainActor.assumeIsolated { _ = NSApp.setActivationPolicy(.regular) }
        }
        center.addObserver(forName: NSWindow.willCloseNotification, object: nil, queue: .main) { note in
            guard Self.isDashboard(note.object) else { return }
            MainActor.assumeIsolated { _ = NSApp.setActivationPolicy(.accessory) }
        }
    }

    private nonisolated static func isDashboard(_ object: Any?) -> Bool {
        guard let window = object as? NSWindow else { return false }
        return MainActor.assumeIsolated {
            window.identifier?.rawValue.hasPrefix("dashboard") == true
                || window.title == GdroxL10n.current.string("common.dashboard_title")
                || window.title == "Gdrox Dashboard"
        }
    }

    /// Launching Gdrox again (Finder, Spotlight) while it runs opens the Dashboard.
    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        NotificationCenter.default.post(name: .gdroxOpenDashboard, object: nil)
        return false
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        if let icon = GdroxAppIcon.load() {
            NSApp.applicationIconImage = icon
        }
    }

    func application(_ application: NSApplication, open urls: [URL]) {
        for url in urls where url.isFileURL && StubFileOpener.isStubFile(url) {
            // The agent lookup does socket I/O: keep it off the main thread (#196).
            Task.detached {
                let result = Result { try StubFileOpener.resolveOpenURL(fileURL: url) }
                await MainActor.run {
                    switch result {
                    case let .success(googleURL):
                        NSWorkspace.shared.open(googleURL)
                    case let .failure(error):
                        let l10n = GdroxL10n.current
                        let alert = NSAlert()
                        alert.alertStyle = .warning
                        alert.messageText = l10n.string("alert.stub_open_failed.title")
                        alert.informativeText = "\(url.lastPathComponent): \(l10n.errorDescription(error))"
                        alert.runModal()
                    }
                }
            }
        }
    }
}

@MainActor
enum GdroxAppIcon {
    private struct MenuBarCacheKey: Hashable {
        let dimmed: Bool
        let badgeColor: NSColor?
    }

    private static let cachedBase: NSImage? = {
        // Not `Bundle.module`: in a packaged app it only knows the build folder of the Mac that made
        // it, and crashes at launch on any other (#513).
        let resources = GdroxL10n.resourceBundle(bundleName: "GdroxMacOS_GdroxApp.bundle")
        guard let url = resources.url(forResource: "AppIcon", withExtension: "png") else {
            return nil
        }
        return NSImage(contentsOf: url)
    }()

    private static var menuBarCache: [MenuBarCacheKey: NSImage] = [:]

    static func load() -> NSImage? {
        cachedBase
    }

    /// Renders (and caches) a crisp 18x18pt Retina menu-bar icon from the bundled Gdrox app icon,
    /// with optional dimming and a subtle corner status dot (paused / safety hold).
    static func menuBarImage(dimmed: Bool = false, badgeColor: NSColor? = nil) -> NSImage? {
        let key = MenuBarCacheKey(dimmed: dimmed, badgeColor: badgeColor)
        if let cached = menuBarCache[key] {
            return cached
        }
        guard let base = cachedBase else { return nil }
        let ptSize = NSSize(width: 18, height: 18)
        let rendered = NSImage(size: ptSize, flipped: false) { rect in
            NSGraphicsContext.current?.imageInterpolation = .high
            // Zoom slightly past the Dock drop-shadow padding so the squircle fills the 18pt slot cleanly.
            let drawRect = rect.insetBy(dx: -1.6, dy: -1.6)
            base.draw(
                in: drawRect,
                from: .zero,
                operation: .sourceOver,
                fraction: dimmed ? 0.45 : 1.0
            )
            if let badgeColor {
                let dotSize: CGFloat = 6.0
                let dotRect = NSRect(
                    x: rect.maxX - dotSize,
                    y: rect.minY,
                    width: dotSize,
                    height: dotSize
                )
                NSColor.black.withAlphaComponent(0.55).setFill()
                NSBezierPath(ovalIn: dotRect.insetBy(dx: -0.7, dy: -0.7)).fill()
                badgeColor.setFill()
                NSBezierPath(ovalIn: dotRect).fill()
            }
            return true
        }
        rendered.isTemplate = false
        menuBarCache[key] = rendered
        return rendered
    }
}

/// Quits Gdrox even while a sheet (such as Add Account) is open. An attached SwiftUI sheet
/// otherwise makes `NSApp.terminate` do nothing, so close every sheet first, then quit once
/// it has gone.
@MainActor
func quitGdrox(vm: GdroxViewModel) {
    vm.showOnboarding = false
    var closedSheet = false
    for win in NSApp.windows {
        if let sheet = win.attachedSheet {
            win.endSheet(sheet)
            closedSheet = true
        }
    }
    DispatchQueue.main.asyncAfter(deadline: .now() + (closedSheet ? 0.3 : 0)) {
        NSApp.terminate(nil)
    }
}

/// Activates Gdrox and makes the hosting window (a sheet, here) key once it is on screen. A menu
/// bar app's sheet otherwise opens behind the app in front, with no keyboard focus.
struct KeyWindowAccessor: NSViewRepresentable {
    func makeNSView(context: Context) -> NSView {
        let view = NSView()
        DispatchQueue.main.async { focus(view) }
        // Again after the sheet's slide-in, which can hand key status back to the parent window.
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.25) { focus(view) }
        return view
    }

    func updateNSView(_ nsView: NSView, context: Context) {}

    @MainActor
    private func focus(_ view: NSView) {
        guard let win = view.window, !win.isKeyWindow || !NSApp.isActive else { return }
        if NSApp.activationPolicy() != .regular {
            NSApp.setActivationPolicy(.regular)
        }
        NSApp.activate(ignoringOtherApps: true)
        win.sheetParent?.orderFrontRegardless()
        win.makeKeyAndOrderFront(nil)
    }
}

@MainActor
func bringDashboardToFront(openWindow: OpenWindowAction) {
    let dashboardTitle = GdroxL10n.current.string("common.dashboard_title")
    let isDashboard: (NSWindow) -> Bool = {
        $0.identifier?.rawValue.hasPrefix("dashboard") == true
            || $0.title == dashboardTitle
            || $0.title == "Gdrox Dashboard"
    }
    // A newly opened Dashboard goes to the screen the user is on (the one with the pointer, where
    // the menu bar panel was clicked); an accessory app's new window otherwise lands on the main one.
    let wasVisible = NSApp.windows.contains { isDashboard($0) && $0.isVisible }
    let mouse = NSEvent.mouseLocation
    let targetScreen = NSScreen.screens.first { NSMouseInRect(mouse, $0.frame, false) }
    // Become a regular app before the window opens: activating in the same tick as the policy
    // change is often ignored, which leaves the Dashboard behind the app in front.
    if NSApp.activationPolicy() != .regular {
        NSApp.setActivationPolicy(.regular)
    }
    openWindow(id: "dashboard")
    let focusWindow: @MainActor () -> Void = {
        if NSApp.activationPolicy() != .regular {
            NSApp.setActivationPolicy(.regular)
        }
        // `NSApp.activate()` only asks the app in front to yield, and a menu bar app is usually
        // refused; the forcing variant still brings Gdrox forward.
        NSApp.activate(ignoringOtherApps: true)
        if let win = NSApp.windows.first(where: isDashboard) {
            if win.isMiniaturized {
                win.deminiaturize(nil)
            }
            if !wasVisible, let screen = targetScreen, win.screen != screen {
                let area = screen.visibleFrame
                var frame = win.frame
                frame.size.width = min(frame.width, area.width)
                frame.size.height = min(frame.height, area.height)
                frame.origin = NSPoint(x: area.midX - frame.width / 2, y: area.midY - frame.height / 2)
                win.setFrame(frame, display: true)
            }
            win.orderFrontRegardless()
            win.makeKeyAndOrderFront(nil)
            // An open sheet (Add Account) takes the keyboard, not the window under it.
            win.attachedSheet?.makeKeyAndOrderFront(nil)
        }
    }
    // Run immediately on the next tick and again briefly after the MenuBarExtra popover dismisses
    // so popover teardown cannot steal key focus back from the dashboard window.
    DispatchQueue.main.async { focusWindow() }
    DispatchQueue.main.asyncAfter(deadline: .now() + 0.08) { focusWindow() }
    // Once more after a first launch of the window, which can take longer to appear.
    DispatchQueue.main.asyncAfter(deadline: .now() + 0.3) { focusWindow() }
}

/// Removes macOS translucent/vibrant glass background from panels, popovers, and windows
/// so text stays crisp and legible regardless of the wallpaper or windows behind it.
private struct OpaqueWindowAccessor: NSViewRepresentable {
    func makeNSView(context: Context) -> NSView {
        let view = NSView()
        DispatchQueue.main.async { applyOpaqueStyle(from: view) }
        return view
    }

    func updateNSView(_ nsView: NSView, context: Context) {
        DispatchQueue.main.async { applyOpaqueStyle(from: nsView) }
    }

    @MainActor
    private func applyOpaqueStyle(from view: NSView) {
        guard let win = view.window else { return }
        win.isOpaque = true
        win.backgroundColor = .windowBackgroundColor
        if let contentView = win.contentView {
            contentView.wantsLayer = true
            contentView.layer?.backgroundColor = NSColor.windowBackgroundColor.cgColor
            // Disable vibrancy on any system NSVisualEffectView backing a MenuBarExtra panel.
            for sub in contentView.subviews {
                if let vev = sub as? NSVisualEffectView {
                    vev.state = .inactive
                    vev.wantsLayer = true
                    vev.layer?.backgroundColor = NSColor.windowBackgroundColor.cgColor
                }
            }
        }
    }
}

extension View {
    /// Keeps the tab bar above the Dashboard's content. On macOS 26 the default style moves the
    /// tabs into the window's title bar, where eight of them overflow behind a "»" button.
    @ViewBuilder
    func dashboardTabBarAboveContent() -> some View {
        if #available(macOS 15.0, *) {
            self.tabViewStyle(.grouped)
        } else {
            self
        }
    }

    func opaquePanelBackground() -> some View {
        self
            .background(Color(nsColor: .windowBackgroundColor).ignoresSafeArea())
            .background(OpaqueWindowAccessor())
    }
}

@main
struct GdroxApp: App {
    @NSApplicationDelegateAdaptor(GdroxAppDelegate.self) private var appDelegate
    @StateObject private var vm = GdroxViewModel()

    var body: some Scene {
        MenuBarExtra {
            MenuBarPopoverView(vm: vm)
                .frame(width: 350)
                .padding(12)
                .opaquePanelBackground()
                .environment(\.locale, vm.l10n.locale)
                .onAppear {
                    if vm.isDashboardVisible {
                        vm.refreshAll()
                    } else {
                        vm.refreshStatusOnly()
                    }
                }
        } label: {
            MenuBarLabel(vm: vm, icon: menuBarIconImage)
        }
        .menuBarExtraStyle(.window)

        Window(vm.l10n.string("common.dashboard_title"), id: "dashboard") {
            DashboardView(vm: vm)
                .frame(minWidth: 820, minHeight: 540)
                .opaquePanelBackground()
                .environment(\.locale, vm.l10n.locale)
                .navigationTitle(vm.l10n.string("common.dashboard_title"))
                .onAppear {
                    vm.isDashboardVisible = true
                    vm.refreshAll()
                }
                .onDisappear {
                    vm.isDashboardVisible = false
                }
        }
        .commands {
            CommandGroup(replacing: .appTermination) {
                Button(vm.l10n.string("common.quit_gdrox")) { quitGdrox(vm: vm) }
                    .keyboardShortcut("q")
            }
        }
    }

    private var menuBarIconImage: NSImage? {
        // Red means the user is needed: a profile wants attention (the popover's top rows say
        // what), or nothing is set up yet on this Mac (the popover offers "Set Up Gdrox…").
        if !vm.attention.isEmpty || vm.needsSetup || vm.selectedProfileUnfinished {
            return GdroxAppIcon.menuBarImage(dimmed: false, badgeColor: .systemRed)
        }
        guard let st = vm.status else {
            if vm.isStartingAgent || vm.isLoading {
                return GdroxAppIcon.menuBarImage(dimmed: false, badgeColor: .systemBlue)
            }
            return GdroxAppIcon.menuBarImage(dimmed: true, badgeColor: nil)
        }
        if st.paused {
            return GdroxAppIcon.menuBarImage(dimmed: true, badgeColor: .systemOrange)
        }
        if st.queue.active_transfers > 0 || vm.liveActivityPhase != nil {
            return GdroxAppIcon.menuBarImage(dimmed: false, badgeColor: .systemBlue)
        }
        return GdroxAppIcon.menuBarImage(dimmed: false, badgeColor: nil)
    }
}

/// Always-rendered label: the one place with `openWindow` that can answer notification clicks.
private struct MenuBarLabel: View {
    @ObservedObject var vm: GdroxViewModel
    let icon: NSImage?
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        Group {
            if let icon {
                Image(nsImage: icon)
            } else {
                Image(systemName: "checkmark.icloud")
            }
        }
        .accessibilityLabel(
            vm.needsSetup ? vm.l10n.string("menubar.accessibility.needs_setup")
                : vm.attention.isEmpty ? vm.l10n.string("menubar.accessibility.default")
                : vm.l10n.string("menubar.accessibility.attention")
        )
        .onChange(of: vm.dashboardOpenRequest) { _, _ in
            bringDashboardToFront(openWindow: openWindow)
        }
        .onReceive(NotificationCenter.default.publisher(for: .gdroxOpenDashboard)) { _ in
            bringDashboardToFront(openWindow: openWindow)
        }
    }
}
