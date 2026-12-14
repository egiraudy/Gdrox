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
import UniformTypeIdentifiers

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
        guard let url = Bundle.module.url(forResource: "AppIcon", withExtension: "png") else {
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
private struct KeyWindowAccessor: NSViewRepresentable {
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
private func bringDashboardToFront(openWindow: OpenWindowAction) {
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

private extension View {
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

/// One "needs you" line with a button to the view that resolves it.
private struct AttentionRow: View {
    let item: AttentionItem
    let showProfile: Bool
    let l10n: GdroxL10n
    let onReview: () -> Void

    var body: some View {
        let message = l10n.attentionMessage(for: item)
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            Image(systemName: "exclamationmark.circle.fill").foregroundStyle(.red)
            Text(showProfile ? "\(item.profileID): \(message)" : message)
                .font(.caption)
                .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 4)
            Button(l10n.string(item.kind == .authRevoked ? "attention.button.sign_in" : "attention.button.review"), action: onReview)
                .controlSize(.small)
        }
    }
}

struct MenuBarPopoverView: View {
    @ObservedObject var vm: GdroxViewModel
    @Environment(\.openWindow) private var openWindow
    private let appIcon = GdroxAppIcon.load()

    /// Opens the Dashboard and closes this menu bar panel: a `.window`-style MenuBarExtra stays
    /// open when another window comes forward, and `dismiss` does not close it.
    private func openDashboard() {
        let panel = NSApp.keyWindow  // the panel whose button was just clicked
        bringDashboardToFront(openWindow: openWindow)
        if let panel,
           panel.identifier?.rawValue.hasPrefix("dashboard") != true,
           panel.title != vm.l10n.string("common.dashboard_title"),
           panel.title != "Gdrox Dashboard" {
            panel.close()
        }
    }

    var body: some View {
        let l10n = vm.l10n
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                if let appIcon {
                    Image(nsImage: appIcon)
                        .resizable()
                        .interpolation(.high)
                        .frame(width: 22, height: 22)
                }
                Text(l10n.string("common.app_name")).font(.headline)
                Spacer()
                if !vm.profiles.isEmpty {
                    Picker(l10n.string("common.profile"), selection: $vm.selectedProfileID) {
                        ForEach(vm.profiles) { p in
                            Text(p.profile_id).tag(p.profile_id)
                        }
                    }
                    .labelsHidden()
                    .frame(width: 130)
                    .onChange(of: vm.selectedProfileID) { _, _ in
                        if vm.isDashboardVisible {
                            vm.refreshAll()
                        } else {
                            vm.refreshStatusOnly()
                        }
                    }
                }
            }

            Divider()

            if !vm.attention.isEmpty {
                VStack(alignment: .leading, spacing: 6) {
                    ForEach(vm.attention) { item in
                        AttentionRow(item: item, showProfile: vm.profiles.count > 1, l10n: l10n) {
                            vm.review(item)
                            openDashboard()
                        }
                    }
                }
                Divider()
            }

            if let st = vm.status {
                VStack(alignment: .leading, spacing: 4) {
                    Text(st.account_email ?? l10n.string("common.authenticated")).font(.subheadline).bold()
                    HStack(spacing: 6) {
                        let stateText = l10n.idleReason(for: st) ?? vm.liveActivityPhase ?? l10n.string("menubar.up_to_date")
                        Text(l10n.format("menubar.mode_state", l10n.syncMode(st.sync_mode), stateText))
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        if !st.paused && vm.liveActivityPhase != nil {
                            ProgressView().controlSize(.mini)
                        }
                    }
                    if let subtitle = l10n.menuBarSubtitle(for: st) {
                        Text(subtitle).font(.caption2).foregroundStyle(.secondary)
                    }
                    HStack(spacing: 12) {
                        Label("\(st.queue.queued_downloads) ↓ (\(l10n.formatBytes(st.queue.queued_download_bytes)))", systemImage: "arrow.down.circle")
                        Label("\(st.queue.queued_uploads) ↑ (\(l10n.formatBytes(st.queue.queued_upload_bytes)))", systemImage: "arrow.up.circle")
                    }
                    .font(.caption)
                    .padding(.top, 4)

                    if !st.network_online {
                        Text(l10n.string("menubar.network_offline"))
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    } else if st.pause_on_metered && st.network_metered {
                        Text(l10n.string("menubar.network_metered"))
                            .font(.caption2)
                            .foregroundStyle(.orange)
                    }
                }

                HStack {
                    if st.isSetupUnfinished {
                        Button(l10n.string("menubar.button.finish_setup")) {
                            vm.finishSetup()
                            openDashboard()
                        }
                        .buttonStyle(.borderedProminent)
                    } else {
                        Button(l10n.string(st.paused ? "menubar.button.resume" : "menubar.button.pause")) { vm.togglePause() }
                        Button(l10n.string("menubar.button.sync_now")) { vm.syncNow() }.disabled(st.paused)
                    }
                    Spacer()
                    Button(l10n.string("menubar.button.dashboard")) {
                        openDashboard()
                    }
                }
            } else if vm.needsSetup {
                VStack(alignment: .leading, spacing: 4) {
                    Text(l10n.string("menubar.welcome.title")).font(.subheadline).bold()
                    Text(l10n.string("menubar.welcome.body"))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
                HStack {
                    Button(l10n.string("menubar.button.setup")) {
                        vm.showOnboarding = true
                        openDashboard()
                    }
                    .buttonStyle(.borderedProminent)
                    Spacer()
                }
            } else if vm.isGeneratingReport {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text(l10n.format("menubar.working_profile", vm.selectedProfileID))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            } else if vm.isStartingAgent || vm.isLoading {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text(l10n.format("menubar.connecting_profile", vm.selectedProfileID))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                HStack {
                    Spacer()
                    Button(l10n.string("menubar.button.dashboard")) {
                        openDashboard()
                    }
                }
            } else if vm.selectedProfileUnfinished {
                Text(l10n.format("menubar.setup_unfinished_profile", vm.selectedProfileID))
                    .font(.caption)
                    .foregroundStyle(.secondary)
                HStack {
                    Button(l10n.string("menubar.button.finish_setup")) {
                        vm.finishSetup()
                        openDashboard()
                    }
                    .buttonStyle(.borderedProminent)
                    Spacer()
                    Button(l10n.string("menubar.button.dashboard")) {
                        openDashboard()
                    }
                }
            } else {
                Text(l10n.format("menubar.agent_not_running", vm.selectedProfileID))
                    .font(.caption)
                    .foregroundStyle(.secondary)
                if let err = vm.lastError {
                    Text(err).font(.caption2).foregroundStyle(.red).lineLimit(3)
                }
                HStack {
                    Button(l10n.string("menubar.button.start_agent")) { vm.startAgentForSelectedProfile() }
                        .buttonStyle(.borderedProminent)
                    Button(l10n.string("common.retry")) { vm.refreshAll() }
                    Spacer()
                    Button(l10n.string("menubar.button.dashboard")) {
                        openDashboard()
                    }
                }
            }

            Divider()
            HStack {
                Button(l10n.string("common.quit_gdrox")) { quitGdrox(vm: vm) }
                Spacer()
                Button(l10n.string("common.refresh")) { vm.refreshAll() }
            }
            .buttonStyle(.link)
            .font(.caption)
        }
    }
}

struct DashboardView: View {
    @ObservedObject var vm: GdroxViewModel
    private let appIcon = GdroxAppIcon.load()

    var body: some View {
        let l10n = vm.l10n
        VStack(spacing: 0) {
            HStack(spacing: 10) {
                if let appIcon {
                    Image(nsImage: appIcon)
                        .resizable()
                        .interpolation(.high)
                        .frame(width: 28, height: 28)
                }
                // Status sits under the title, in a row that keeps its height when idle, so its
                // changing length never moves the title, the profile picker or the content below.
                VStack(alignment: .leading, spacing: 3) {
                    Text(l10n.string("dashboard.header.title")).font(.title3).bold()
                        .lineLimit(1)
                        .fixedSize()
                    // A confirmation (banner) briefly takes the row over the live phase (#68).
                    let banner = vm.bannerMessage
                    let tint: Color = banner == nil ? .teal : .green
                    HStack(spacing: 5) {
                        if banner == nil {
                            ProgressView().controlSize(.mini)
                        }
                        Text(banner ?? vm.liveActivityPhase ?? " ")
                            .font(.caption)
                            .foregroundStyle(tint)
                            .lineLimit(1)
                            .truncationMode(.middle)
                    }
                    .padding(.horizontal, 8)
                    .padding(.vertical, 3)
                    .background(tint.opacity(0.14))
                    .clipShape(Capsule())
                    .help(banner ?? "")
                    .opacity(banner == nil && vm.liveActivityPhase == nil ? 0 : 1)
                }
                .layoutPriority(1)
                Spacer()
                if !vm.profiles.isEmpty {
                    Picker(l10n.string("common.profile"), selection: $vm.selectedProfileID) {
                        ForEach(vm.profiles) { p in
                            Text("\(p.profile_id) (\(p.account_email ?? l10n.string("common.unauthenticated")))")
                                .tag(p.profile_id)
                        }
                    }
                    .frame(width: 260)
                    .onChange(of: vm.selectedProfileID) { _, _ in
                        if vm.isDashboardVisible {
                            vm.refreshAll()
                        } else {
                            vm.refreshStatusOnly()
                        }
                    }
                }
                Button {
                    vm.showOnboarding = true
                } label: {
                    Label(l10n.string("dashboard.button.add_account"), systemImage: "person.badge.plus")
                }
                Button(l10n.string("common.refresh")) { vm.refreshAll() }
            }
            .padding()
            .sheet(isPresented: $vm.showOnboarding) {
                OnboardingSheet(vm: vm)
                    .environment(\.locale, l10n.locale)
            }

            if let err = vm.lastError, !vm.needsSetup {
                Text(err)
                    .font(.caption)
                    .foregroundStyle(.red)
                    .textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.horizontal)
                    .padding(.bottom, 4)
            }

            // An agent left running from another build (#272).
            if let warning = vm.agentBuildWarning {
                HStack(spacing: 8) {
                    Image(systemName: "arrow.triangle.2.circlepath").foregroundStyle(.orange)
                    Text(warning)
                        .font(.caption)
                        .fixedSize(horizontal: false, vertical: true)
                    Spacer()
                    Button(l10n.string("common.restart_agent")) { vm.restartAgent() }
                        .controlSize(.small)
                        .disabled(vm.isStartingAgent)
                }
                .padding(8)
                .background(Color.orange.opacity(0.12))
                .clipShape(RoundedRectangle(cornerRadius: 6))
                .padding(.horizontal)
                .padding(.bottom, 6)
            }

            let profileAttention = vm.attention.filter { $0.profileID == vm.selectedProfileID }
            if !profileAttention.isEmpty {
                VStack(alignment: .leading, spacing: 6) {
                    ForEach(profileAttention) { item in
                        AttentionRow(item: item, showProfile: false, l10n: l10n) { vm.review(item) }
                    }
                }
                .padding(.horizontal)
                .padding(.bottom, 6)
            }

            TabView(selection: $vm.dashboardTab) {
                StatusQueueTab(vm: vm)
                    .tabItem { Label(l10n.string("dashboard.tab.status"), systemImage: "gauge") }
                    .tag(DashboardTab.status)
                SelectiveSyncTab(vm: vm)
                    .tabItem { Label(l10n.string("dashboard.tab.folders"), systemImage: "folder") }
                    .tag(DashboardTab.folders)
                ConflictsTab(vm: vm)
                    .tabItem { Label(l10n.string("dashboard.tab.conflicts"), systemImage: "exclamationmark.triangle") }
                    .tag(DashboardTab.conflicts)
                DisambiguatedTab(vm: vm)
                    .tabItem {
                        Label(
                            vm.disambiguatedItems.isEmpty
                                ? l10n.string("dashboard.tab.duplicates")
                                : l10n.format("dashboard.tab.duplicates_count", Int64(vm.disambiguatedItems.count)),
                            systemImage: "doc.on.doc"
                        )
                    }
                    .tag(DashboardTab.duplicates)
                JournalTab(vm: vm)
                    .tabItem { Label(l10n.string("dashboard.tab.journal"), systemImage: "list.bullet.rectangle") }
                    .tag(DashboardTab.journal)
                HoldingTab(vm: vm)
                    .tabItem { Label(l10n.string("dashboard.tab.holding"), systemImage: "archivebox") }
                    .tag(DashboardTab.holding)
                SafetyGateTab(vm: vm)
                    .tabItem { Label(l10n.string("dashboard.tab.safety_gate"), systemImage: "shield.lefthalf.filled") }
                    .tag(DashboardTab.safetyGate)
                SettingsTab(vm: vm)
                    .tabItem { Label(l10n.string("dashboard.tab.settings"), systemImage: "gearshape") }
                    .tag(DashboardTab.settings)
                AboutTab(vm: vm)
                    .tabItem { Label(l10n.string("dashboard.tab.about"), systemImage: "info.circle") }
                    .tag(DashboardTab.about)
            }
            .dashboardTabBarAboveContent()
            .padding()
        }
    }
}

struct StatusQueueTab: View {
    @ObservedObject var vm: GdroxViewModel

    var body: some View {
        let l10n = vm.l10n
        ScrollView {
            VStack(alignment: .leading, spacing: 12) {
                if let st = vm.status {
                    GroupBox(l10n.string("status.box.profile_queue")) {
                        Grid(alignment: .leading, horizontalSpacing: 16, verticalSpacing: 6) {
                            GridRow { Text(l10n.string("status.label.account")).bold(); Text(st.account_email ?? "-") }
                            GridRow { Text(l10n.string("status.label.sync_root")).bold(); Text(st.sync_root ?? "-") }
                            GridRow { Text(l10n.string("status.label.sync_mode")).bold(); Text(l10n.syncMode(st.sync_mode)) }
                            GridRow {
                                Text(l10n.string("status.label.state")).bold()
                                HStack(spacing: 6) {
                                    Text(l10n.idleReason(for: st) ?? vm.liveActivityPhase ?? l10n.string("menubar.up_to_date"))
                                    if !st.paused && vm.liveActivityPhase != nil {
                                        ProgressView().controlSize(.small)
                                    }
                                }
                            }
                            GridRow {
                                Text(l10n.string("status.label.last_sync")).bold()
                                Text(
                                    st.last_sync_pst.map { l10n.formatTimestamp($0) }
                                        ?? (l10n.idleReason(for: st) != nil
                                            ? l10n.string("status.last_sync.not_yet_run")
                                            : l10n.string("sync_phase.refreshing_initial_status"))
                                )
                            }
                            GridRow { Text(l10n.string("status.label.active_transfers")).bold(); Text("\(st.queue.active_transfers)") }
                            GridRow {
                                Text(l10n.string("status.label.queued_downloads")).bold()
                                Text(l10n.format(
                                    "status.queued_items_format",
                                    l10n.plural("plural.items", count: st.queue.queued_downloads),
                                    l10n.formatBytes(st.queue.queued_download_bytes)
                                ))
                            }
                            GridRow {
                                Text(l10n.string("status.label.queued_uploads")).bold()
                                Text(l10n.format(
                                    "status.queued_items_format",
                                    l10n.plural("plural.items", count: st.queue.queued_uploads),
                                    l10n.formatBytes(st.queue.queued_upload_bytes)
                                ))
                            }
                            GridRow { Text(l10n.string("status.label.open_conflicts")).bold(); Text("\(st.open_conflicts)") }
                            GridRow { Text(l10n.string("status.label.held_items")).bold(); Text("\(st.held_count)") }
                            GridRow { Text(l10n.string("status.label.pending_safety_holds")).bold(); Text("\(st.pending_safety_holds)") }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(6)
                    }

                    if st.isSetupUnfinished {
                        HStack {
                            Text(l10n.string("status.choose_folder_prompt"))
                                .foregroundStyle(.secondary)
                            Button(l10n.string("menubar.button.finish_setup")) { vm.finishSetup() }
                                .buttonStyle(.borderedProminent)
                        }
                    } else {
                        HStack {
                            Button(l10n.string(st.paused ? "status.button.resume_sync" : "status.button.pause_sync")) { vm.togglePause() }
                            Button(l10n.string("menubar.button.sync_now")) { vm.syncNow() }.disabled(st.paused)
                            if st.sync_mode == "DryRunPendingReview" {
                                Button(l10n.string("status.button.generate_dry_run")) { vm.generateDryRunReport() }
                                    .help(l10n.string("status.help.generate_dry_run"))
                                if vm.report != nil {
                                    Button(l10n.string("status.button.approve_read_only")) { vm.approveInitialReport(enableWrite: false) }
                                        .buttonStyle(.borderedProminent)
                                }
                            } else {
                                Button(l10n.string("status.button.dry_run_diff")) { vm.loadDryRunReport() }
                            }
                            if st.sync_mode == "ReadOnly" {
                                Button(l10n.string("status.button.enable_write")) { vm.setWriteMode(enabled: true) }
                                    .help(l10n.string("status.help.enable_write"))
                            } else if st.sync_mode == "ReadWrite" {
                                Button(l10n.string("status.button.switch_read_only")) { vm.setWriteMode(enabled: false) }
                            }
                        }

                        SyncWorkersPanel(queue: st.queue, paused: st.paused, l10n: l10n)
                    }
                } else if vm.needsSetup {
                    GroupBox(l10n.string("menubar.welcome.title")) {
                        VStack(alignment: .leading, spacing: 8) {
                            Text(l10n.string("status.welcome.body"))
                                .foregroundStyle(.secondary)
                                .fixedSize(horizontal: false, vertical: true)
                            Button {
                                vm.showOnboarding = true
                            } label: {
                                Label(l10n.string("status.button.add_account_ellipsis"), systemImage: "person.badge.plus")
                            }
                            .buttonStyle(.borderedProminent)
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(6)
                    }
                } else if vm.isGeneratingReport {
                    HStack(spacing: 8) {
                        ProgressView().controlSize(.small)
                        Text(l10n.format("menubar.working_profile", vm.selectedProfileID))
                            .foregroundStyle(.secondary)
                    }
                    .padding(.vertical, 8)
                } else if vm.isStartingAgent || vm.isLoading {
                    HStack(spacing: 8) {
                        ProgressView().controlSize(.small)
                        Text(l10n.format("status.starting_agent_profile", vm.selectedProfileID))
                            .foregroundStyle(.secondary)
                    }
                    .padding(.vertical, 8)
                } else if vm.selectedProfileUnfinished {
                    HStack {
                        Text(l10n.string("status.choose_folder_prompt"))
                            .foregroundStyle(.secondary)
                        Button(l10n.string("menubar.button.finish_setup")) { vm.finishSetup() }
                            .buttonStyle(.borderedProminent)
                    }
                    .padding(.vertical, 8)
                } else {
                    HStack(spacing: 10) {
                        Text(l10n.format("status.agent_not_running_profile", vm.selectedProfileID))
                            .foregroundStyle(.secondary)
                        Button(l10n.string("menubar.button.start_agent")) { vm.startAgentForSelectedProfile() }
                            .buttonStyle(.borderedProminent)
                        Button(l10n.string("common.retry")) { vm.refreshAll() }
                    }
                }

                if let rep = vm.report {
                    GroupBox(l10n.string("status.dry_run.box_title")) {
                        VStack(alignment: .leading, spacing: 4) {
                            Text(l10n.format("status.dry_run.adopt", Int64(clamping: rep.adopt_count)))
                            Text(l10n.format(
                                "status.dry_run.download",
                                l10n.plural("plural.items", count: rep.download_count),
                                l10n.formatBytes(rep.download_bytes)
                            ))
                            Text(l10n.format(
                                "status.dry_run.upload",
                                l10n.plural("plural.items", count: rep.upload_count),
                                l10n.formatBytes(rep.upload_bytes)
                            ))
                            Text(l10n.format("status.dry_run.conflicts", Int64(clamping: rep.conflict_count)))
                            Text(l10n.format("status.dry_run.disambiguations", Int64(clamping: rep.disambiguation_count)))
                            Text(l10n.format("status.dry_run.skipped", Int64(clamping: rep.skipped_count)))
                            if !rep.actions.isEmpty {
                                DisclosureGroup(l10n.format("status.dry_run.planned_actions", Int64(clamping: rep.action_count))) {
                                    ScrollView {
                                        LazyVStack(alignment: .leading, spacing: 1) {
                                            ForEach(Array(rep.actions.enumerated()), id: \.offset) { _, line in
                                                Text(line).font(.system(.caption2, design: .monospaced))
                                                    .textSelection(.enabled)
                                            }
                                            if rep.action_count > UInt64(rep.actions.count) {
                                                Text(l10n.format(
                                                    "status.dry_run.more_actions",
                                                    Int64(clamping: rep.action_count - UInt64(rep.actions.count))
                                                ))
                                                    .font(.caption2).foregroundStyle(.secondary)
                                            }
                                        }
                                    }
                                    .frame(maxHeight: 280)
                                }
                                .font(.caption)
                            }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(6)
                    }
                }

                Toggle(l10n.string("status.toggle.supervisor_login"), isOn: Binding(
                    get: { vm.supervisorRegistered },
                    set: { vm.toggleSupervisor(enable: $0) }
                ))
            }
            .padding(.bottom, 8)
        }
    }
}

private struct SyncWorkersPanel: View {
    let queue: QueueSnapshotDTO
    let paused: Bool
    let l10n: GdroxL10n

    private let gridColumns = [
        GridItem(.flexible(), spacing: 8),
        GridItem(.flexible(), spacing: 8),
    ]

    private var downloadCap: Int { queue.effectiveDownloadWorkers }
    private var uploadCap: Int { queue.effectiveUploadWorkers }
    private var activeDownloads: Int { queue.active_workers.filter(\.isDownload).count }
    private var activeUploads: Int { queue.active_workers.filter(\.isUpload).count }

    /// Google Drive API quota state, so idle workers can be told apart from throttling.
    private var quotaPill: some View {
        let limited = queue.rate_limited_secs > 0
        let text = limited
            ? l10n.format("workers.rate_limited", Int64(clamping: queue.rate_limited_secs))
            : l10n.format("workers.quota_used", Int64(queue.quota_used_percent))
        return Label(text, systemImage: limited ? "hourglass" : "gauge.with.dots.needle.33percent")
            .font(.caption)
            .foregroundStyle(limited ? Color.orange : Color.secondary)
            .help(l10n.string(limited ? "workers.help.rate_limited" : "workers.help.quota_ok"))
    }

    var body: some View {
        GroupBox {
            VStack(alignment: .leading, spacing: 10) {
                HStack(spacing: 10) {
                    Label(l10n.string("workers.title"), systemImage: "cpu")
                        .font(.headline)
                    Spacer()
                    quotaPill
                    workerCountPill(
                        icon: "arrow.down.circle.fill",
                        label: l10n.format("workers.pill.dl", Int64(activeDownloads), Int64(downloadCap)),
                        active: activeDownloads > 0,
                        tint: .blue
                    )
                    workerCountPill(
                        icon: "arrow.up.circle.fill",
                        label: l10n.format("workers.pill.ul", Int64(activeUploads), Int64(uploadCap)),
                        active: activeUploads > 0,
                        tint: .green
                    )
                }

                workerPoolSection(
                    title: l10n.string("workers.section.download"),
                    direction: "download",
                    capacity: downloadCap,
                    activeCount: activeDownloads,
                    tint: .blue,
                    activeIcon: "arrow.down.circle.fill",
                    idleIcon: "arrow.down.circle"
                )

                Divider()

                workerPoolSection(
                    title: l10n.string("workers.section.upload"),
                    direction: "upload",
                    capacity: uploadCap,
                    activeCount: activeUploads,
                    tint: .green,
                    activeIcon: "arrow.up.circle.fill",
                    idleIcon: "arrow.up.circle"
                )
            }
            .padding(6)
        }
    }

    private func workerCountPill(icon: String, label: String, active: Bool, tint: Color) -> some View {
        HStack(spacing: 4) {
            Image(systemName: icon)
                .font(.caption)
                .foregroundStyle(active ? tint : .secondary)
            Text(label)
                .font(.caption.monospacedDigit())
                .fontWeight(active ? .semibold : .regular)
                .foregroundStyle(active ? tint : .secondary)
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 3)
        .background(active ? tint.opacity(0.14) : Color.secondary.opacity(0.10))
        .clipShape(Capsule())
    }

    private func workerPoolSection(
        title: String,
        direction: String,
        capacity: Int,
        activeCount: Int,
        tint: Color,
        activeIcon: String,
        idleIcon: String
    ) -> some View {
        let slotsByID = Dictionary(
            queue.active_workers
                .filter { $0.direction == direction }
                .map { ($0.worker_id, $0) },
            uniquingKeysWith: { _, latest in latest }
        )
        return VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                Text(title)
                    .font(.subheadline)
                    .fontWeight(.semibold)
                HStack(spacing: 3) {
                    ForEach(1...capacity, id: \.self) { slot in
                        let busy = slotsByID[slot] != nil
                        Circle()
                            .fill(busy ? tint : Color.secondary.opacity(0.28))
                            .frame(width: 7, height: 7)
                    }
                }
                Spacer()
                Text(
                    activeCount == 0
                        ? l10n.string(paused ? "status.state.paused" : "workers.state.idle")
                        : l10n.format("workers.state.active_count", Int64(activeCount))
                )
                    .font(.caption)
                    .foregroundStyle(activeCount > 0 ? tint : .secondary)
            }

            LazyVGrid(columns: gridColumns, spacing: 6) {
                ForEach(1...capacity, id: \.self) { slot in
                    WorkerSlotCard(
                        slot: slot,
                        worker: slotsByID[slot],
                        paused: paused,
                        tint: tint,
                        activeIcon: activeIcon,
                        idleIcon: idleIcon,
                        l10n: l10n
                    )
                }
            }
        }
    }
}

private struct WorkerSlotCard: View {
    let slot: Int
    let worker: ActiveWorkerDTO?
    let paused: Bool
    let tint: Color
    let activeIcon: String
    let idleIcon: String
    let l10n: GdroxL10n

    var body: some View {
        HStack(spacing: 8) {
            HStack(spacing: 4) {
                Image(systemName: worker != nil ? activeIcon : idleIcon)
                    .font(.caption)
                    .foregroundStyle(worker != nil ? tint : .secondary)
                Text("#\(slot)")
                    .font(.caption.monospacedDigit())
                    .fontWeight(.semibold)
                    .foregroundStyle(worker != nil ? .primary : .secondary)
            }
            .frame(width: 34, alignment: .leading)

            if let worker {
                ProgressView()
                    .controlSize(.mini)
                VStack(alignment: .leading, spacing: 1) {
                    Text(worker.fileName)
                        .font(.caption)
                        .fontWeight(.medium)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    if let parent = worker.parentPath {
                        Text(parent)
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                            .truncationMode(.head)
                    }
                }
                Spacer(minLength: 4)
                Text(l10n.formatBytes(worker.size_bytes))
                    .font(.caption2.monospacedDigit())
                    .foregroundStyle(.secondary)
            } else {
                Text(l10n.string(paused ? "status.state.paused" : "workers.state.idle"))
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Spacer()
            }
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 6)
        .frame(maxWidth: .infinity, minHeight: 34, alignment: .leading)
        .background(worker != nil ? tint.opacity(0.09) : Color.secondary.opacity(0.05))
        .overlay(
            RoundedRectangle(cornerRadius: 6)
                .stroke(worker != nil ? tint.opacity(0.32) : Color.secondary.opacity(0.14), lineWidth: 1)
        )
        .clipShape(RoundedRectangle(cornerRadius: 6))
        .help(worker?.rel_path ?? l10n.format("workers.help.slot_idle", Int64(slot)))
    }
}

private struct VisibleFolderRow: Identifiable {
    let node: FolderTreeNodeDTO
    let depth: Int
    var id: String { node.folder_id }
}

struct SelectiveSyncTab: View {
    @ObservedObject var vm: GdroxViewModel
    @State private var searchText: String = ""
    @State private var expandedFolderIDs: Set<String> = []

    var body: some View {
        let l10n = vm.l10n
        VStack(alignment: .leading, spacing: 8) {
            if !vm.sharedDrives.isEmpty {
                GroupBox(l10n.string("folders.shared_drives.box_title")) {
                    VStack(alignment: .leading, spacing: 6) {
                        ForEach(vm.sharedDrives) { drive in
                            HStack(spacing: 8) {
                                Image(systemName: "externaldrive.connected.to.line.below")
                                    .foregroundStyle(drive.enabled ? .blue : .secondary)
                                VStack(alignment: .leading, spacing: 1) {
                                    Text(drive.name).bold()
                                    let lastPolled = drive.last_polled_pst.map { l10n.formatTimestamp($0) } ?? l10n.string("common.never")
                                    Text(l10n.format("folders.shared_drives.meta", drive.drive_id, lastPolled))
                                        .font(.caption2)
                                        .foregroundStyle(.secondary)
                                }
                                Spacer()
                                if drive.enabled {
                                    Button(l10n.string("folders.shared_drives.poll_now")) {
                                        vm.pollSharedDriveNow(driveID: drive.drive_id)
                                    }
                                    .controlSize(.small)
                                }
                                Toggle("", isOn: Binding(
                                    get: { drive.enabled },
                                    set: { vm.toggleSharedDrive(driveID: drive.drive_id, enabled: $0) }
                                ))
                                .labelsHidden()
                                .toggleStyle(.switch)
                            }
                        }
                    }
                    .padding(4)
                }
            }

            HStack {
                TextField(l10n.string("folders.filter.placeholder"), text: $searchText)
                    .textFieldStyle(.roundedBorder)
                Text(l10n.string("folders.filter.hint"))
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            if vm.folderTree.isEmpty {
                ContentUnavailableView(
                    l10n.string("folders.empty.title"),
                    systemImage: "folder",
                    description: Text(l10n.string("folders.empty.description"))
                )
            } else {
                // A search with no match keeps Save and Cancel visible for staged changes (#197).
                if visibleRows.isEmpty {
                    ContentUnavailableView.search(text: searchText)
                } else {
                let effectiveMap = vm.effectiveFolderSelections
                let statusMap = FolderTreeNodeDTO.computeSyncStatusMap(
                    vm.folderTree,
                    effectiveIncluded: effectiveMap
                )
                let unsavedIDs = vm.unsavedChangedFolderIDs
                List(visibleRows) { row in
                    let isSearching = !searchText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                    let isExpanded = isSearching || expandedFolderIDs.contains(row.node.folder_id)
                    let syncStatus = statusMap[row.node.folder_id] ?? row.node.syncStatus()
                    let isUnsavedChanged = unsavedIDs.contains(row.node.folder_id)
                    let effectiveIncluded = effectiveMap[row.node.folder_id] ?? (row.node.rule == "include")
                    FolderTreeRow(
                        node: row.node,
                        depth: row.depth,
                        isExpanded: isExpanded,
                        syncStatus: syncStatus,
                        effectiveIncluded: effectiveIncluded,
                        isUnsavedChanged: isUnsavedChanged,
                        isSaving: vm.isSavingFolderSelections,
                        l10n: l10n,
                        onToggleExpand: { toggleExpanded(row.node.folder_id) },
                        onCheckboxTap: {
                            if case .partial = syncStatus {
                                if !row.node.children.isEmpty && !isExpanded {
                                    toggleExpanded(row.node.folder_id)
                                }
                            } else {
                                vm.toggleFolderCheckbox(folderID: row.node.folder_id)
                            }
                        }
                    )
                }
                .listStyle(.inset(alternatesRowBackgrounds: true))
                }

                HStack(spacing: 10) {
                    if vm.isSavingFolderSelections {
                        ProgressView().controlSize(.small)
                        Text(l10n.string("folders.saving_changes"))
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    } else if let err = vm.folderSaveError {
                        Image(systemName: "exclamationmark.triangle.fill")
                            .foregroundStyle(.red)
                        Text(err)
                            .font(.caption)
                            .textSelection(.enabled)
                            .fixedSize(horizontal: false, vertical: true)
                    } else if vm.hasUnsavedFolderChanges {
                        let count = vm.unsavedChangedFolderIDs.count
                        Image(systemName: "pencil.circle.fill")
                            .foregroundStyle(.blue)
                        Text(l10n.plural("plural.folders_changed", count: count))
                        .font(.caption)
                        .fontWeight(.medium)
                    } else {
                        Text(l10n.string("folders.staged_hint"))
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }

                    Spacer()

                    Button(l10n.string("folders.button.select_all")) { vm.setAllFolders(included: true) }
                        .disabled(vm.folderTree.isEmpty || vm.isSavingFolderSelections)
                    Button(l10n.string("folders.button.unselect_all")) { vm.setAllFolders(included: false) }
                        .disabled(vm.folderTree.isEmpty || vm.isSavingFolderSelections)

                    Button(l10n.string("common.cancel")) {
                        vm.cancelFolderSelectionChanges()
                    }
                    .disabled(!vm.hasUnsavedFolderChanges || vm.isSavingFolderSelections)

                    Button(l10n.string("common.save")) {
                        vm.saveFolderSelectionChanges()
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(!vm.hasUnsavedFolderChanges || vm.isSavingFolderSelections)
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 8)
                .background(
                    vm.hasUnsavedFolderChanges
                        ? Color.blue.opacity(0.10)
                        : Color.secondary.opacity(0.06)
                )
                .clipShape(RoundedRectangle(cornerRadius: 8))
            }
        }
    }

    private func toggleExpanded(_ folderID: String) {
        if expandedFolderIDs.contains(folderID) {
            expandedFolderIDs.remove(folderID)
        } else {
            expandedFolderIDs.insert(folderID)
        }
    }

    private var visibleRows: [VisibleFolderRow] {
        let query = searchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let tree = query.isEmpty ? vm.folderTree : filterNodes(vm.folderTree, query: query)
        let forceExpand = !query.isEmpty
        var rows: [VisibleFolderRow] = []
        flatten(tree, depth: 0, forceExpand: forceExpand, into: &rows)
        return rows
    }

    private func flatten(
        _ nodes: [FolderTreeNodeDTO],
        depth: Int,
        forceExpand: Bool,
        into out: inout [VisibleFolderRow]
    ) {
        for node in nodes {
            out.append(VisibleFolderRow(node: node, depth: depth))
            if !node.children.isEmpty && (forceExpand || expandedFolderIDs.contains(node.folder_id)) {
                flatten(node.children, depth: depth + 1, forceExpand: forceExpand, into: &out)
            }
        }
    }

    private func filterNodes(_ nodes: [FolderTreeNodeDTO], query: String) -> [FolderTreeNodeDTO] {
        var out: [FolderTreeNodeDTO] = []
        for n in nodes {
            let matchingChildren = filterNodes(n.children, query: query)
            if n.name.lowercased().contains(query) || !matchingChildren.isEmpty {
                out.append(
                    FolderTreeNodeDTO(
                        folder_id: n.folder_id,
                        name: n.name,
                        total_files: n.total_files,
                        total_bytes: n.total_bytes,
                        rule: n.rule,
                        has_explicit_rule: n.has_explicit_rule,
                        pending_changes: n.pending_changes,
                        active_syncing: n.active_syncing,
                        children: matchingChildren
                    )
                )
            }
        }
        return out
    }
}

struct FolderTreeRow: View {
    let node: FolderTreeNodeDTO
    let depth: Int
    let isExpanded: Bool
    let syncStatus: FolderSyncStatus
    let effectiveIncluded: Bool
    let isUnsavedChanged: Bool
    let isSaving: Bool
    let l10n: GdroxL10n
    let onToggleExpand: () -> Void
    let onCheckboxTap: () -> Void

    private var isPartial: Bool {
        if case .partial = syncStatus { return true }
        return false
    }

    var body: some View {
        HStack(alignment: .center, spacing: 6) {
            if !node.children.isEmpty {
                Button(action: onToggleExpand) {
                    Image(systemName: isExpanded ? "chevron.down" : "chevron.right")
                        .font(.system(size: 11, weight: .semibold))
                        .foregroundStyle(.secondary)
                        .frame(width: 18, height: 22, alignment: .center)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
            } else {
                Color.clear.frame(width: 18, height: 22)
            }

            Button(action: onCheckboxTap) {
                Image(systemName: checkboxIcon)
                    .font(.system(size: 15, weight: .medium))
                    .foregroundStyle(checkboxColor)
                    .frame(width: 20, height: 22, alignment: .center)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .disabled(isSaving)
            .help(checkboxHelpText)

            Image(systemName: folderIcon)
                .foregroundStyle(.secondary)

            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 6) {
                    Text(l10n.folderDisplayName(folderID: node.folder_id, name: node.name))
                        .fontWeight(syncStatus.hasSyncedContent ? .semibold : .regular)
                    Text(statusBadgeText)
                        .font(.caption2)
                        .padding(.horizontal, 6)
                        .padding(.vertical, 1)
                        .background(indicatorColor.opacity(0.15))
                        .foregroundStyle(indicatorColor)
                        .clipShape(Capsule())
                    if isUnsavedChanged {
                        Text(l10n.string("folders.badge.unsaved"))
                            .font(.caption2)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 1)
                            .background(Color.purple.opacity(0.16))
                            .foregroundStyle(.purple)
                            .clipShape(Capsule())
                    }
                }
                Text(l10n.format(
                    "folders.files_and_size",
                    l10n.plural("plural.files", count: node.total_files),
                    l10n.formatBytes(node.total_bytes)
                ))
                    .font(.caption2)
                    .foregroundStyle(.secondary)
            }

            Spacer()

            if node.active_syncing {
                HStack(spacing: 5) {
                    ProgressView()
                        .controlSize(.mini)
                    Text(
                        node.pending_changes > 1
                            ? l10n.format("folders.syncing_count", Int64(clamping: node.pending_changes))
                            : l10n.string("folders.syncing_ellipsis")
                    )
                    .font(.caption2)
                    .fontWeight(.medium)
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 3)
                .background(Color.teal.opacity(0.16))
                .foregroundStyle(.teal)
                .clipShape(Capsule())
                .help(l10n.string("folders.help.active_syncing"))
            } else if node.pending_changes > 0 {
                HStack(spacing: 4) {
                    Image(systemName: "clock.arrow.circlepath")
                        .font(.system(size: 10, weight: .semibold))
                    Text(l10n.plural("plural.pending_changes", count: node.pending_changes))
                    .font(.caption2)
                    .fontWeight(.medium)
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 3)
                .background(Color.orange.opacity(0.16))
                .foregroundStyle(.orange)
                .clipShape(Capsule())
                .help(l10n.plural("plural.pending_changes_help", count: node.pending_changes))
            }
        }
        .padding(.leading, CGFloat(depth) * 20)
        .padding(.vertical, 2)
    }

    private var checkboxIcon: String {
        switch syncStatus {
        case .synced:
            return "checkmark.square.fill"
        case .partial:
            return "minus.square.fill"
        case .notSynced:
            return "square"
        }
    }

    private var checkboxColor: Color {
        if node.active_syncing {
            return .teal
        }
        if node.pending_changes > 0 {
            return .orange
        }
        switch syncStatus {
        case .synced: return .green
        case .partial: return .blue
        case .notSynced: return .secondary
        }
    }

    private var folderIcon: String {
        // The agent's row for files directly in My Drive (ROOT_FILES_RULE_ID in gdrox-core).
        if node.folder_id == "gdrox:root-files" {
            return syncStatus.hasSyncedContent ? "doc.on.doc.fill" : "doc.on.doc"
        }
        switch syncStatus {
        case .synced, .partial: return "folder.fill"
        case .notSynced: return "folder"
        }
    }

    private var indicatorColor: Color {
        switch syncStatus {
        case .synced: return .green
        case .partial: return .blue
        case .notSynced: return .secondary
        }
    }

    private var statusBadgeText: String {
        switch syncStatus {
        case .synced:
            return l10n.string("folders.badge.synced")
        case let .partial(count):
            if effectiveIncluded {
                return l10n.string("folders.badge.partial")
            }
            return l10n.plural("plural.synced_subfolders", count: count)
        case .notSynced:
            return l10n.string((!isUnsavedChanged && node.rule == "detached") ? "folders.badge.detached" : "folders.badge.excluded")
        }
    }

    private var checkboxHelpText: String {
        switch syncStatus {
        case .synced:
            return l10n.string("folders.help.checkbox_synced")
        case let .partial(count):
            if effectiveIncluded {
                return l10n.string("folders.help.checkbox_partial_included")
            }
            return l10n.plural("plural.partial_subfolders_help", count: count)
        case .notSynced:
            return l10n.string("folders.help.checkbox_not_synced")
        }
    }
}

struct ConflictsTab: View {
    @ObservedObject var vm: GdroxViewModel

    var body: some View {
        let l10n = vm.l10n
        if vm.conflicts.isEmpty {
            ContentUnavailableView(
                l10n.string("conflicts.empty.title"),
                systemImage: "checkmark.circle",
                description: Text(l10n.string("conflicts.empty.description"))
            )
        } else {
            List(vm.conflicts) { conflict in
                VStack(alignment: .leading, spacing: 6) {
                    HStack {
                        Text(l10n.format(
                            "conflicts.row.header",
                            conflict.id,
                            l10n.conflictStatus(conflict.status),
                            l10n.conflictKind(conflict.kind)
                        ))
                            .bold()
                        Spacer()
                        if conflict.status == "open" {
                            if conflict.kind == "edit_vs_delete" {
                                Button(l10n.string("conflicts.button.keep_edited")) { vm.resolveConflict(id: conflict.id, resolution: "keep_both") }
                                    .controlSize(.small)
                                Button(l10n.string("conflicts.button.delete_again"), role: .destructive) {
                                    vm.resolveConflict(id: conflict.id, resolution: "delete_again")
                                }
                                .controlSize(.small)
                                .help(l10n.string("conflicts.help.delete_again"))
                            } else {
                                Button(l10n.string("conflicts.button.open_both")) { openBoth(conflict) }
                                    .controlSize(.small)
                                Button(l10n.string("conflicts.button.keep_both")) { vm.resolveConflict(id: conflict.id, resolution: "keep_both") }
                                    .controlSize(.small)
                                Button(l10n.string("conflicts.button.keep_remote")) { vm.resolveConflict(id: conflict.id, resolution: "keep_remote") }
                                    .controlSize(.small)
                                Button(l10n.string("conflicts.button.keep_local")) { vm.resolveConflict(id: conflict.id, resolution: "keep_local") }
                                    .controlSize(.small)
                                    .buttonStyle(.borderedProminent)
                            }
                        }
                    }
                    Text(l10n.format("conflicts.detected", l10n.formatTimestamp(conflict.detected_at_pst)))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    if let orig = conflict.original_path {
                        Text(l10n.format("conflicts.remote_original", orig)).font(.caption2).foregroundStyle(.secondary)
                    }
                    if let copy = conflict.conflicted_copy_path {
                        Text(l10n.format("conflicts.local_copy", copy)).font(.caption2).foregroundStyle(.secondary)
                    }
                }
                .padding(.vertical, 4)
            }
        }
    }

    private func openBoth(_ conflict: ConflictDTO) {
        guard let root = vm.status?.sync_root else { return }
        let rootURL = URL(fileURLWithPath: root)
        if let orig = conflict.original_path {
            NSWorkspace.shared.open(rootURL.appendingPathComponent(orig))
        }
        if let copy = conflict.conflicted_copy_path {
            NSWorkspace.shared.open(rootURL.appendingPathComponent(copy))
        }
    }
}

struct JournalTab: View {
    @ObservedObject var vm: GdroxViewModel

    private var commonActions: [(String, String)] {
        let l10n = vm.l10n
        return [
            (l10n.string("journal.filter.all_actions"), ""),
            (l10n.activityAction("download_new"), "download_new"),
            (l10n.activityAction("download_replace"), "download_replace"),
            (l10n.activityAction("restore_deleted"), "restore_deleted"),
            (l10n.activityAction("upload_new"), "upload_new"),
            (l10n.activityAction("upload_update"), "upload_update"),
            (l10n.activityAction("trash_remote"), "trash_remote"),
            (l10n.activityAction("hold_local"), "hold_local"),
            (l10n.activityAction("conflict_edit_edit"), "conflict_edit_edit"),
            (l10n.activityAction("safety_hold_approved"), "safety_hold_approved"),
            (l10n.activityAction("export_offline_copy"), "export_offline_copy"),
        ]
    }

    var body: some View {
        let l10n = vm.l10n
        VStack(spacing: 8) {
            HStack(spacing: 8) {
                Picker(l10n.string("journal.picker.window"), selection: $vm.journalDays) {
                    Text(l10n.string("journal.window.24h")).tag(1)
                    Text(l10n.plural("plural.days", count: 7)).tag(7)
                    Text(l10n.plural("plural.days", count: 30)).tag(30)
                    Text(l10n.plural("plural.days", count: 45)).tag(45)
                }
                .frame(width: 150)
                .onChange(of: vm.journalDays) { _, _ in vm.applyJournalFilters() }

                Picker(l10n.string("journal.picker.action"), selection: $vm.journalActionFilter) {
                    ForEach(commonActions, id: \.1) { label, val in
                        Text(label).tag(val)
                    }
                }
                .frame(width: 210)
                .onChange(of: vm.journalActionFilter) { _, _ in vm.applyJournalFilters() }

                TextField(l10n.string("journal.filter.placeholder"), text: $vm.journalPathFilter)
                    .textFieldStyle(.roundedBorder)
                    .onSubmit { vm.applyJournalFilters() }

                Button(l10n.string("journal.button.filter")) { vm.applyJournalFilters() }
                if !vm.journalActionFilter.isEmpty || !vm.journalPathFilter.isEmpty || vm.journalDays != 45 {
                    Button(l10n.string("journal.button.reset")) {
                        vm.journalDays = 45
                        vm.journalActionFilter = ""
                        vm.journalPathFilter = ""
                        vm.applyJournalFilters()
                    }
                }
            }

            List(vm.activityLog) { entry in
                HStack {
                    Text(l10n.formatTimestamp(entry.timestamp_pst))
                        .font(.system(.caption, design: .monospaced))
                        .frame(width: 190, alignment: .leading)
                    Text(l10n.activityAction(entry.action))
                        .bold()
                        .frame(width: 165, alignment: .leading)
                    Text(l10n.activityOutcome(entry.outcome))
                        .font(.caption)
                        .frame(width: 75, alignment: .leading)
                    VStack(alignment: .leading, spacing: 1) {
                        Text(entry.rel_path ?? entry.detail ?? "-").lineLimit(1)
                        if entry.rel_path != nil, let detail = entry.detail, !detail.isEmpty {
                            Text(detail).font(.caption).foregroundStyle(.secondary).lineLimit(2)
                        }
                    }
                    .help(entry.detail ?? "")
                    Spacer()
                    if let b = entry.bytes {
                        Text(l10n.formatBytes(b)).font(.caption).foregroundStyle(.secondary)
                    }
                }
            }
        }
    }
}

struct HoldingTab: View {
    @ObservedObject var vm: GdroxViewModel
    @State private var itemPendingDelete: HeldItemDTO?
    @State private var confirmEmpty = false

    var body: some View {
        let l10n = vm.l10n
        Group {
            if vm.heldItems.isEmpty {
                ContentUnavailableView(
                    l10n.string("holding.empty.title"),
                    systemImage: "archivebox",
                    description: Text(l10n.string("holding.empty.description"))
                )
            } else {
                VStack(spacing: 0) {
                HStack {
                    Label(l10n.format("holding.header.usage", l10n.formatBytes(heldTotalBytes)), systemImage: "internaldrive")
                        .font(.headline)
                    Text(l10n.plural("plural.items", count: vm.heldItems.count))
                        .foregroundStyle(.secondary)
                    Spacer()
                    Button(l10n.string("holding.button.empty"), role: .destructive) { confirmEmpty = true }
                }
                .padding(8)
                List(vm.heldItems) { item in
                    HStack {
                        VStack(alignment: .leading) {
                            Text(item.original_path).bold()
                            Text(l10n.format(
                                "holding.row.meta",
                                l10n.formatBytes(item.size_bytes),
                                l10n.formatTimestamp(item.held_at_pst),
                                l10n.formatTimestamp(item.expires_at_pst),
                                l10n.heldItemReason(item.reason)
                            ))
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        Spacer()
                        HStack(spacing: 8) {
                            Button(l10n.string("holding.button.restore")) { vm.restoreHeldItem(id: item.id) }
                            Button(l10n.string("holding.button.delete"), role: .destructive) {
                                itemPendingDelete = item
                            }
                        }
                    }
                }
                }
            }
        }
        .alert(l10n.string("holding.alert.empty.title"), isPresented: $confirmEmpty) {
            Button(l10n.string("common.cancel"), role: .cancel) {}
            Button(l10n.string("holding.alert.empty.confirm"), role: .destructive) { vm.emptyHolding() }
        } message: {
            Text(l10n.format(
                "holding.alert.empty.message",
                l10n.plural("plural.items", count: vm.heldItems.count),
                l10n.formatBytes(heldTotalBytes)
            ))
        }
        .alert(
            l10n.string("holding.alert.delete.title"),
            isPresented: Binding(
                get: { itemPendingDelete != nil },
                set: { if !$0 { itemPendingDelete = nil } }
            ),
            presenting: itemPendingDelete
        ) { item in
            Button(l10n.string("common.cancel"), role: .cancel) { itemPendingDelete = nil }
            Button(l10n.string("holding.alert.delete.confirm"), role: .destructive) {
                let id = item.id
                itemPendingDelete = nil
                vm.deleteHeldItem(id: id)
            }
        } message: { item in
            Text(l10n.format(
                "holding.alert.delete.message",
                item.original_path,
                l10n.formatBytes(item.size_bytes)
            ))
        }
    }

    private var heldTotalBytes: UInt64 { vm.heldItems.reduce(0) { $0 + $1.size_bytes } }
}

struct SafetyGateTab: View {
    @ObservedObject var vm: GdroxViewModel
    @State private var expandedHoldIDs: Set<Int64> = []

    var body: some View {
        let l10n = vm.l10n
        if vm.safetyHolds.isEmpty {
            ContentUnavailableView(
                l10n.string("safety.empty.title"),
                systemImage: "checkmark.shield",
                description: Text(l10n.string("safety.empty.description"))
            )
        } else {
            List(vm.safetyHolds) { hold in
                VStack(alignment: .leading, spacing: 6) {
                    HStack {
                        Text(l10n.format(
                            "safety.row.header",
                            hold.id,
                            l10n.safetyHoldStatus(hold.status),
                            l10n.plural("plural.items", count: hold.item_count),
                            l10n.formatBytes(hold.total_bytes)
                        ))
                            .bold()
                        Text(l10n.safetyHoldDirection(hold.direction))
                            .font(.caption2)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(directionColor(hold.direction).opacity(0.15))
                            .foregroundStyle(directionColor(hold.direction))
                            .clipShape(Capsule())
                        Spacer()
                        if hold.status == "pending" {
                            Button(l10n.string(hold.direction.hasPrefix("upload_") ? "safety.button.keep_paused" : "safety.button.restore_keep")) {
                                vm.resolveSafetyHold(id: hold.id, approve: false)
                            }
                            .help(l10n.safetyHoldRestoreHelp(hold.direction))
                        }
                        // An upload guard kept paused can still be allowed later (#125).
                        if hold.status == "pending" || (hold.status == "restored" && hold.direction.hasPrefix("upload_")) {
                            Button(l10n.safetyHoldApproveLabel(hold.direction)) {
                                vm.resolveSafetyHold(id: hold.id, approve: true)
                            }
                            .buttonStyle(.borderedProminent)
                        }
                    }
                    Text(l10n.format("safety.row.reason", hold.reason, l10n.formatTimestamp(hold.created_at_pst)))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    let isExpanded = expandedHoldIDs.contains(hold.id)
                    if isExpanded, let all = vm.fullHoldPaths[hold.id] {
                        // Can be thousands of paths: lazy and scrollable (#196).
                        ScrollView {
                            LazyVStack(alignment: .leading, spacing: 1) {
                                ForEach(Array(all.enumerated()), id: \.offset) { _, path in
                                    Text("• \(path)").font(.caption2).foregroundStyle(.secondary)
                                        .textSelection(.enabled)
                                }
                            }
                        }
                        .frame(maxHeight: 240)
                    } else {
                        ForEach(Array(hold.sample_paths.prefix(5)), id: \.self) { path in
                            Text("• \(path)").font(.caption2).foregroundStyle(.secondary)
                        }
                    }
                    if hold.item_count > 5 || hold.sample_paths.count > 5 {
                        Button(
                            isExpanded
                                ? l10n.string("safety.button.hide_full_list")
                                : l10n.format("safety.button.review_full_list", l10n.plural("plural.items", count: hold.item_count))
                        ) {
                            if isExpanded {
                                expandedHoldIDs.remove(hold.id)
                            } else {
                                expandedHoldIDs.insert(hold.id)
                                vm.loadFullHoldPaths(id: hold.id)
                            }
                        }
                        .buttonStyle(.link)
                        .font(.caption2)
                    }
                }
                .padding(.vertical, 4)
            }
        }
    }

    private func directionColor(_ dir: String) -> Color {
        switch dir {
        case "local_to_remote": return .red
        case "upload_ransomware_guard": return .purple
        case "upload_merge_guard": return .blue
        default: return .orange
        }
    }
}

struct DisambiguatedTab: View {
    @ObservedObject var vm: GdroxViewModel
    @State private var itemToRename: DisambiguatedItemDTO?
    @State private var newNameInput: String = ""

    var body: some View {
        let l10n = vm.l10n
        Group {
            if vm.disambiguatedItems.isEmpty {
                ContentUnavailableView(
                    l10n.string("duplicates.empty.title"),
                    systemImage: "doc.on.doc",
                    description: Text(l10n.string("duplicates.empty.description"))
                )
            } else {
                List(vm.disambiguatedItems) { item in
                    HStack {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(item.local_name).bold()
                            Text(l10n.format("duplicates.row.meta", item.drive_name, item.rel_path))
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        Spacer()
                        Button(l10n.string("duplicates.button.rename")) {
                            itemToRename = item
                            newNameInput = item.local_name
                        }
                        .disabled(vm.status?.sync_mode != "ReadWrite")
                    }
                }
            }
        }
        .sheet(item: $itemToRename) { item in
            VStack(alignment: .leading, spacing: 12) {
                Text(l10n.string("duplicates.sheet.title")).font(.headline)
                Text(l10n.format("duplicates.sheet.original_name", item.drive_name)).font(.caption).foregroundStyle(.secondary)
                Text(l10n.format("duplicates.sheet.current_path", item.rel_path)).font(.caption).foregroundStyle(.secondary)
                TextField(l10n.string("duplicates.sheet.placeholder"), text: $newNameInput)
                    .textFieldStyle(.roundedBorder)
                HStack {
                    Spacer()
                    Button(l10n.string("common.cancel")) { itemToRename = nil }
                    Button(l10n.string("duplicates.sheet.confirm")) {
                        let targetName = newNameInput.trimmingCharacters(in: .whitespacesAndNewlines)
                        let fid = item.file_id
                        itemToRename = nil
                        if !targetName.isEmpty {
                            vm.renameDisambiguated(fileID: fid, newName: targetName)
                        }
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(newNameInput.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }
            }
            .padding(16)
            .frame(width: 420)
            .opaquePanelBackground()
            .environment(\.locale, l10n.locale)
        }
    }
}

/// What this Mac runs, for a bug report (#235).
struct AboutTab: View {
    @ObservedObject var vm: GdroxViewModel
    @State private var copied = false
    private let appIcon = GdroxAppIcon.load()
    private let notice = GdroxAbout.legalText("NOTICE")
    private let trademarks = GdroxAbout.legalText("TRADEMARKS.md")

    private var diagnostics: String {
        GdroxDiagnostics.text(app: vm.buildInfo, agent: vm.aboutAgent)
    }

    var body: some View {
        let l10n = vm.l10n
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                HStack(spacing: 12) {
                    if let appIcon {
                        Image(nsImage: appIcon)
                            .resizable()
                            .interpolation(.high)
                            .frame(width: 56, height: 56)
                    }
                    VStack(alignment: .leading, spacing: 3) {
                        Text(l10n.string("common.app_name")).font(.title2).bold()
                        Text(l10n.string("about.tagline"))
                            .foregroundStyle(.secondary)
                    }
                }

                GroupBox(l10n.string("about.box.versions")) {
                    Grid(alignment: .leading, horizontalSpacing: 14, verticalSpacing: 6) {
                        GridRow {
                            Text(l10n.string("about.label.app")).foregroundStyle(.secondary)
                            Text(l10n.buildInfoDisplayText(vm.buildInfo)).textSelection(.enabled)
                        }
                        GridRow {
                            Text(l10n.format("about.label.agent", vm.selectedProfileID)).foregroundStyle(.secondary)
                            Text(l10n.agentVersionText(vm.aboutAgent)).textSelection(.enabled)
                        }
                        GridRow {
                            Text(l10n.string("about.label.ipc_protocol")).foregroundStyle(.secondary)
                            Text("\(GdroxProtocol.version)")
                        }
                        GridRow {
                            Text(l10n.string("about.label.macos")).foregroundStyle(.secondary)
                            Text(ProcessInfo.processInfo.operatingSystemVersionString)
                        }
                        GridRow {
                            Text(l10n.string("about.label.architecture")).foregroundStyle(.secondary)
                            Text(GdroxDiagnostics.currentArchitecture)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(6)
                    if case let .running(_, agentBuild) = vm.aboutAgent,
                       let warning = l10n.agentBuildWarning(app: vm.buildInfo, agentBuild: agentBuild) {
                        HStack {
                            Text(warning).font(.caption).foregroundStyle(.orange)
                            Spacer()
                            Button(l10n.string("common.restart_agent")) { vm.restartAgent() }
                                .controlSize(.small)
                                .disabled(vm.isStartingAgent)
                        }
                        .padding(.horizontal, 6)
                    }
                    HStack {
                        Button(l10n.string(copied ? "about.button.copied" : "about.button.copy_diagnostics")) {
                            let pb = NSPasteboard.general
                            pb.clearContents()
                            pb.setString(diagnostics, forType: .string)
                            copied = true
                        }
                        .help(l10n.string("about.help.copy_diagnostics"))
                        Button(l10n.string("about.button.check_agent")) { vm.refreshAboutAgent() }
                        Spacer()
                    }
                    .padding(6)
                }

                GroupBox(l10n.string("about.box.links")) {
                    VStack(alignment: .leading, spacing: 6) {
                        Link(l10n.string("about.link.repository"), destination: GdroxAbout.repositoryURL)
                        Link(l10n.string("about.link.user_guide"), destination: GdroxAbout.userGuideURL)
                        Link(l10n.string("about.link.report_issue"), destination: GdroxAbout.reportIssueURL)
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(6)
                }

                GroupBox(l10n.string("about.box.legal")) {
                    VStack(alignment: .leading, spacing: 8) {
                        Text(l10n.string("about.legal.copyright"))
                        HStack(spacing: 4) {
                            Text(l10n.string("about.legal.licensed_under"))
                            Link(l10n.string("about.legal.apache"), destination: GdroxAbout.licenseURL)
                        }
                        HStack(spacing: 4) {
                            Text(l10n.string("about.legal.third_party"))
                            Link("cargo-deny", destination: GdroxAbout.thirdPartyPolicyURL)
                        }
                        .fixedSize(horizontal: false, vertical: true)
                        if let notice {
                            DisclosureGroup(l10n.string("about.legal.notice")) {
                                Text(notice).font(.caption).textSelection(.enabled)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                            }
                        }
                        if let trademarks {
                            DisclosureGroup(l10n.string("about.legal.trademarks")) {
                                Text(trademarks).font(.caption).textSelection(.enabled)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                            }
                        }
                    }
                    .font(.callout)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(6)
                }
            }
            .padding()
        }
        .onAppear { vm.refreshAboutAgent() }
        .onChange(of: vm.selectedProfileID) { _, _ in
            copied = false
            vm.refreshAboutAgent()
        }
        .onChange(of: vm.aboutAgent) { _, _ in copied = false }
    }
}

struct SettingsTab: View {
    @ObservedObject var vm: GdroxViewModel
    @State private var pauseOnMetered: Bool = false
    @State private var downloadLimitEnabled: Bool = false
    @State private var downloadKBpsText: String = "2048"
    @State private var uploadLimitEnabled: Bool = false
    @State private var uploadKBpsText: String = "1024"
    @State private var selectedTimezone: String = TimeZone.current.identifier
    @State private var debugAPILogging: Bool = false
    @State private var loadedFromAgent: Bool = false

    private var availableTimezones: [String] {
        var ids = Set(TimeZone.knownTimeZoneIdentifiers)
        ids.insert("UTC")
        if !selectedTimezone.isEmpty {
            ids.insert(selectedTimezone)
        }
        return ids.sorted()
    }

    var body: some View {
        let l10n = vm.l10n
        // Scrolls instead of clipping when the window is shorter than the settings (#197).
        ScrollView {
        VStack(alignment: .leading, spacing: 14) {
            GroupBox(l10n.string("settings.language.box_title")) {
                VStack(alignment: .leading, spacing: 6) {
                    HStack(spacing: 8) {
                        Text(l10n.string("settings.language.label"))
                            .frame(width: 240, alignment: .leading)
                        Picker("", selection: $vm.appLanguage) {
                            ForEach(AppLanguage.allCases) { option in
                                Text(l10n.languageOptionLabel(option)).tag(option)
                            }
                        }
                        .labelsHidden()
                        .frame(maxWidth: 230)
                    }
                    Text(l10n.string("settings.language.hint"))
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(6)
            }

            AccountSettingsBox(vm: vm)

            GroupBox(l10n.string("settings.host.box_title")) {
                if let st = vm.status {
                    Grid(alignment: .leading, horizontalSpacing: 16, verticalSpacing: 6) {
                        GridRow {
                            Text(l10n.string("settings.host.network")).bold()
                            Text(l10n.string(
                                st.network_online
                                    ? (st.network_metered ? "settings.host.network.metered" : "settings.host.network.online")
                                    : "settings.host.network.offline"
                            ))
                        }
                        GridRow {
                            Text(l10n.string("settings.host.power")).bold()
                            Text(l10n.string(st.on_battery ? "settings.host.power.battery" : "settings.host.power.ac"))
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(6)
                } else {
                    Text(l10n.string("settings.host.disconnected"))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .padding(6)
                }
            }

            GroupBox(l10n.string("settings.bandwidth.box_title")) {
                VStack(alignment: .leading, spacing: 10) {
                    Toggle(l10n.string("settings.bandwidth.pause_metered"), isOn: $pauseOnMetered)

                    HStack {
                        Toggle(l10n.string("settings.bandwidth.limit_dl"), isOn: $downloadLimitEnabled)
                            .frame(width: 260, alignment: .leading)
                        TextField(l10n.string("settings.bandwidth.kibs"), text: $downloadKBpsText)
                            .textFieldStyle(.roundedBorder)
                            .frame(width: 110)
                            .disabled(!downloadLimitEnabled)
                    }

                    HStack {
                        Toggle(l10n.string("settings.bandwidth.limit_ul"), isOn: $uploadLimitEnabled)
                            .frame(width: 260, alignment: .leading)
                        TextField(l10n.string("settings.bandwidth.kibs"), text: $uploadKBpsText)
                            .textFieldStyle(.roundedBorder)
                            .frame(width: 110)
                            .disabled(!uploadLimitEnabled)
                    }

                    HStack(spacing: 8) {
                        Text(l10n.string("settings.bandwidth.timezone"))
                            .frame(width: 260, alignment: .leading)
                        Picker("", selection: $selectedTimezone) {
                            ForEach(availableTimezones, id: \.self) { tz in
                                Text(tz).tag(tz)
                            }
                        }
                        .labelsHidden()
                        .frame(maxWidth: 230)
                        Button(l10n.string("settings.bandwidth.use_system")) {
                            selectedTimezone = TimeZone.current.identifier
                        }
                        .controlSize(.small)
                        .help(l10n.format("settings.bandwidth.help_system_tz", TimeZone.current.identifier))
                    }

                    HStack {
                        Toggle(l10n.string("settings.bandwidth.debug_logging"), isOn: $debugAPILogging)
                        Spacer()
                        Button(l10n.string("settings.bandwidth.show_log")) {
                            let log = GdroxAgentFiles.agentLogURL(profileID: vm.selectedProfileID)
                            if FileManager.default.fileExists(atPath: log.path) {
                                NSWorkspace.shared.open(log)
                            } else {
                                vm.bannerMessage = l10n.format("settings.bandwidth.no_log", vm.selectedProfileID)
                            }
                        }
                        .controlSize(.small)
                        .help(l10n.string("settings.bandwidth.help_show_log"))
                    }

                    let dl = BandwidthCapInput(enabled: downloadLimitEnabled, text: downloadKBpsText)
                    let ul = BandwidthCapInput(enabled: uploadLimitEnabled, text: uploadKBpsText)
                    let capsValid = dl != .invalid && ul != .invalid
                    HStack {
                        Button(l10n.string("settings.bandwidth.apply")) {
                            vm.saveSettings(
                                pauseOnMetered: pauseOnMetered,
                                maxDownloadKBps: dl.kbps,
                                maxUploadKBps: ul.kbps,
                                timezone: selectedTimezone,
                                debugAPILogging: debugAPILogging
                            )
                        }
                        .buttonStyle(.borderedProminent)
                        .disabled(vm.status == nil || !capsValid)
                        if capsValid {
                            Text(l10n.string("settings.bandwidth.apply_hint"))
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        } else {
                            Text(l10n.string("settings.bandwidth.invalid_caps"))
                                .font(.caption)
                                .foregroundStyle(.red)
                        }
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(6)
            }

            GroupBox(l10n.string("settings.login.box_title")) {
                Toggle(l10n.string("settings.login.toggle"), isOn: Binding(
                    get: { vm.supervisorRegistered },
                    set: { vm.toggleSupervisor(enable: $0) }
                ))
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(6)
            }

            GroupBox(l10n.string("settings.updates.box_title")) {
                VStack(alignment: .leading, spacing: 6) {
                    HStack {
                        Text(l10n.format("settings.updates.current_version", l10n.buildInfoDisplayText(vm.buildInfo))).font(.caption)
                        Spacer()
                        Button(l10n.string("settings.updates.check")) { vm.checkForUpdates() }
                    }
                    if let msg = vm.updateStatusMessage {
                        Text(msg).font(.caption2).foregroundStyle(.secondary)
                    }
                    if let upd = vm.availableUpdate,
                       (try? UpdateManifestValidator.validateDownloadURL(upd.download_url)) != nil {
                        HStack {
                            Text(l10n.format("settings.updates.sha256", String(upd.sha256.prefix(16))))
                                .font(.system(.caption2, design: .monospaced))
                            Spacer()
                            Button(l10n.string("settings.updates.download_verify")) { vm.downloadUpdate(upd) }
                                .controlSize(.small)
                        }
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(6)
            }
        }
        .padding(.trailing, 4)
        }
        .onAppear { syncFieldsFromSettings() }
        .onChange(of: vm.selectedProfileID) { _, _ in
            loadedFromAgent = false
            syncFieldsFromSettings()
        }
        .onChange(of: vm.settings) { _, _ in syncFieldsFromSettings() }
    }

    private func syncFieldsFromSettings() {
        guard let s = vm.settings else {
            pauseOnMetered = false
            downloadLimitEnabled = false
            uploadLimitEnabled = false
            selectedTimezone = TimeZone.current.identifier
            debugAPILogging = false
            loadedFromAgent = false
            return
        }
        pauseOnMetered = s.pause_on_metered
        debugAPILogging = s.debug_api_logging ?? false
        if let dl = s.max_download_bytes_per_sec, dl > 0 {
            downloadLimitEnabled = true
            downloadKBpsText = "\(max(1, dl / 1024))"
        } else {
            downloadLimitEnabled = false
        }
        if let ul = s.max_upload_bytes_per_sec, ul > 0 {
            uploadLimitEnabled = true
            uploadKBpsText = "\(max(1, ul / 1024))"
        } else {
            uploadLimitEnabled = false
        }
        if let tz = s.timezone, !tz.isEmpty {
            selectedTimezone = tz
        } else if !loadedFromAgent {
            selectedTimezone = TimeZone.current.identifier
        }
        loadedFromAgent = true
    }
}

private enum OnboardingAuthMethod: String, CaseIterable, Identifiable {
    case oauth
    case serviceAccount
    var id: String { rawValue }

    func label(l10n: GdroxL10n) -> String {
        switch self {
        case .oauth: return l10n.string("onboarding.auth.oauth")
        case .serviceAccount: return l10n.string("onboarding.auth.service_account")
        }
    }
}

/// Sync folder and account removal for the selected profile; works without a running agent.
private struct AccountSettingsBox: View {
    @ObservedObject var vm: GdroxViewModel
    @State private var confirmRemove = false

    var body: some View {
        let l10n = vm.l10n
        let profile = vm.profiles.first { $0.profile_id == vm.selectedProfileID }
        GroupBox(l10n.string("settings.account.box_title")) {
            VStack(alignment: .leading, spacing: 8) {
                Text("\(vm.selectedProfileID) • \(profile?.account_email ?? l10n.string("common.not_signed_in"))")
                HStack {
                    Text(l10n.format("settings.account.sync_folder", profile?.sync_root ?? l10n.string("common.not_set")))
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                    Spacer()
                    Button(l10n.string("settings.account.change_folder")) {
                        let panel = NSOpenPanel()
                        panel.canChooseDirectories = true
                        panel.canChooseFiles = false
                        panel.canCreateDirectories = true
                        panel.allowsMultipleSelection = false
                        if panel.runModal() == .OK, let url = panel.url, url.path != profile?.sync_root {
                            vm.changeSyncFolder(to: url.path)
                        }
                    }
                    .disabled(profile?.account_email == nil || vm.isGeneratingReport)
                }
                Text(l10n.string("settings.account.change_folder_hint"))
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                HStack {
                    Spacer()
                    Button(l10n.string("settings.account.remove_button"), role: .destructive) { confirmRemove = true }
                        .disabled(profile == nil || vm.isGeneratingReport)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(6)
        }
        .confirmationDialog(
            l10n.format("settings.account.remove_confirm_title", vm.selectedProfileID),
            isPresented: $confirmRemove
        ) {
            Button(l10n.string("settings.account.remove_confirm_action"), role: .destructive) {
                vm.removeAccount(profileID: vm.selectedProfileID)
            }
        } message: {
            Text(l10n.string("settings.account.remove_confirm_message"))
        }
    }
}

struct OnboardingSheet: View {
    @ObservedObject var vm: GdroxViewModel
    @Environment(\.dismiss) private var dismiss
    @State private var profileName: String = "work"
    @State private var authMethod: OnboardingAuthMethod = .oauth
    @State private var serviceAccountKeyPath: String = ""
    @State private var serviceAccountSubject: String = ""
    @State private var syncRootPath: String = ""
    /// The folder last sent to `gdrox config`, so a failed save is not retried in a loop.
    @State private var attemptedSyncRoot: String?

    private var profileValid: Bool {
        let trimmed = profileName.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !trimmed.isEmpty, trimmed.count <= 16 else { return false }
        return trimmed.allSatisfy { ($0 >= "a" && $0 <= "z") || ($0 >= "0" && $0 <= "9") || $0 == "-" || $0 == "_" }
    }

    /// Saves the chosen folder once the profile is signed in, so a folder picked before sign-in
    /// or left without clicking Generate is not silently dropped. Returns true if a save started.
    @discardableResult
    private func saveFolderIfReady() -> Bool {
        let pid = profileName.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard profileValid, !syncRootPath.isEmpty, !vm.onboardingBusy, syncRootPath != attemptedSyncRoot,
              vm.profiles.contains(where: { $0.profile_id == pid && $0.account_email != nil })
        else { return false }
        attemptedSyncRoot = syncRootPath
        vm.runOnboardingConfigure(profileID: pid, syncRoot: syncRootPath)
        return true
    }

    var body: some View {
        let l10n = vm.l10n
        VStack(alignment: .leading, spacing: 14) {
            Text(l10n.string("onboarding.title")).font(.title3).bold()
            Text(l10n.string("onboarding.subtitle"))
                .font(.caption)
                .foregroundStyle(.secondary)

            GroupBox(l10n.string("onboarding.step1.title")) {
                VStack(alignment: .leading, spacing: 10) {
                    HStack {
                        Text(l10n.string("onboarding.profile_id")).frame(width: 95, alignment: .leading)
                        TextField(l10n.string("onboarding.profile_placeholder"), text: $profileName)
                            .textFieldStyle(.roundedBorder)
                    }

                    Picker(l10n.string("onboarding.auth_method"), selection: $authMethod) {
                        ForEach(OnboardingAuthMethod.allCases) { method in
                            Text(method.label(l10n: l10n)).tag(method)
                        }
                    }
                    .pickerStyle(.segmented)

                    switch authMethod {
                    case .oauth:
                        HStack {
                            Button(l10n.string("onboarding.button.sign_in_google")) {
                                vm.runOnboardingSignIn(profileID: profileName)
                            }
                            .buttonStyle(.borderedProminent)
                            .disabled(!profileValid || vm.onboardingBusy)
                            Spacer()
                        }
                        Text(l10n.string("onboarding.oauth_hint"))
                            .font(.caption2)
                            .foregroundStyle(.secondary)

                    case .serviceAccount:
                        HStack {
                            Text(l10n.string("onboarding.json_key")).frame(width: 95, alignment: .leading)
                            TextField(l10n.string("onboarding.json_key_placeholder"), text: $serviceAccountKeyPath)
                                .textFieldStyle(.roundedBorder)
                            Button(l10n.string("common.choose")) {
                                let panel = NSOpenPanel()
                                panel.canChooseDirectories = false
                                panel.canChooseFiles = true
                                panel.allowsMultipleSelection = false
                                panel.allowedContentTypes = [.json]
                                if panel.runModal() == .OK, let url = panel.url {
                                    serviceAccountKeyPath = url.path
                                }
                            }
                        }
                        HStack {
                            Text(l10n.string("onboarding.subject")).frame(width: 95, alignment: .leading)
                            TextField(l10n.string("onboarding.subject_placeholder"), text: $serviceAccountSubject)
                                .textFieldStyle(.roundedBorder)
                        }
                        HStack {
                            Button(l10n.string("onboarding.button.connect_sa")) {
                                vm.runOnboardingServiceAccountSignIn(
                                    profileID: profileName,
                                    keyPath: serviceAccountKeyPath,
                                    subject: serviceAccountSubject
                                )
                            }
                            .buttonStyle(.borderedProminent)
                            .disabled(!profileValid || serviceAccountKeyPath.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || vm.onboardingBusy)
                            Spacer()
                        }
                        Text(l10n.string("onboarding.sa_hint"))
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    }
                }
                .padding(6)
            }

            GroupBox(l10n.string("onboarding.step2.title")) {
                VStack(alignment: .leading, spacing: 8) {
                    HStack {
                        TextField(l10n.string("onboarding.folder_placeholder"), text: $syncRootPath)
                            .textFieldStyle(.roundedBorder)
                        Button(l10n.string("common.choose")) {
                            let panel = NSOpenPanel()
                            panel.canChooseDirectories = true
                            panel.canChooseFiles = false
                            panel.canCreateDirectories = true
                            panel.allowsMultipleSelection = false
                            if panel.runModal() == .OK, let url = panel.url {
                                syncRootPath = url.path
                                saveFolderIfReady()
                            }
                        }
                    }
                    HStack {
                        Button(l10n.string("onboarding.button.save_folder")) {
                            attemptedSyncRoot = syncRootPath
                            vm.runOnboardingConfigure(profileID: profileName, syncRoot: syncRootPath)
                        }
                        .disabled(!profileValid || syncRootPath.isEmpty || vm.onboardingBusy)
                        if vm.onboardingBusy {
                            ProgressView().controlSize(.small)
                        }
                    }
                    Text(l10n.string("onboarding.step2_hint"))
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
                .padding(6)
            }

            if !vm.onboardingLog.isEmpty {
                ScrollView {
                    Text(vm.onboardingLog)
                        .font(.system(.caption, design: .monospaced))
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
                .frame(height: 110)
                .padding(6)
                .background(Color.secondary.opacity(0.08))
                .clipShape(RoundedRectangle(cornerRadius: 6))
            }

            HStack {
                Spacer()
                Button(l10n.string("common.done")) {
                    // An unsaved folder is saved first; the sheet stays open to show the result.
                    if saveFolderIfReady() { return }
                    vm.refreshAll()
                    dismiss()
                }
            }
        }
        .padding(18)
        .frame(width: 560)
        .opaquePanelBackground()
        .background(KeyWindowAccessor())
        .onChange(of: vm.onboardingBusy) { _, busy in
            if !busy { saveFolderIfReady() }
        }
        .onAppear {
            if let pid = vm.onboardingProfileID {
                profileName = pid
                vm.onboardingProfileID = nil
            }
        }
    }
}
