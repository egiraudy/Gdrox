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
            window.identifier?.rawValue.hasPrefix("dashboard") == true || window.title == "Gdrox Dashboard"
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
                        let alert = NSAlert()
                        alert.alertStyle = .warning
                        alert.messageText = "Cannot Open Google Workspace Stub"
                        alert.informativeText = "\(url.lastPathComponent): \(error.localizedDescription)"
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
    let isDashboard: (NSWindow) -> Bool = {
        $0.identifier?.rawValue == "dashboard" || $0.title == "Gdrox Dashboard"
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
                .frame(width: 340)
                .padding(12)
                .opaquePanelBackground()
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

        Window("Gdrox Dashboard", id: "dashboard") {
            DashboardView(vm: vm)
                .frame(minWidth: 780, minHeight: 540)
                .opaquePanelBackground()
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
                Button("Quit Gdrox") { quitGdrox(vm: vm) }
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
            vm.needsSetup ? "Gdrox needs to be set up"
                : vm.attention.isEmpty ? "Gdrox" : "Gdrox needs your attention"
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
    let onReview: () -> Void

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            Image(systemName: "exclamationmark.circle.fill").foregroundStyle(.red)
            Text(showProfile ? "\(item.profileID): \(item.message)" : item.message)
                .font(.caption)
                .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 4)
            Button(item.kind == .authRevoked ? "Sign In" : "Review", action: onReview)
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
        if let panel, panel.identifier?.rawValue != "dashboard", panel.title != "Gdrox Dashboard" {
            panel.close()
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                if let appIcon {
                    Image(nsImage: appIcon)
                        .resizable()
                        .interpolation(.high)
                        .frame(width: 22, height: 22)
                }
                Text("Gdrox").font(.headline)
                Spacer()
                if !vm.profiles.isEmpty {
                    Picker("Profile", selection: $vm.selectedProfileID) {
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
                        AttentionRow(item: item, showProfile: vm.profiles.count > 1) {
                            vm.review(item)
                            openDashboard()
                        }
                    }
                }
                Divider()
            }

            if let st = vm.status {
                VStack(alignment: .leading, spacing: 4) {
                    Text(st.account_email ?? "Authenticated").font(.subheadline).bold()
                    HStack(spacing: 6) {
                        Text("Mode: \(st.sync_mode) • \(st.idleReason ?? vm.liveActivityPhase ?? "Up to date")")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        if !st.paused && vm.liveActivityPhase != nil {
                            ProgressView().controlSize(.mini)
                        }
                    }
                    if let subtitle = st.menuBarSubtitle {
                        Text(subtitle).font(.caption2).foregroundStyle(.secondary)
                    }
                    HStack(spacing: 12) {
                        Label("\(st.queue.queued_downloads) ↓ (\(formatByteCount(st.queue.queued_download_bytes)))", systemImage: "arrow.down.circle")
                        Label("\(st.queue.queued_uploads) ↑ (\(formatByteCount(st.queue.queued_upload_bytes)))", systemImage: "arrow.up.circle")
                    }
                    .font(.caption)
                    .padding(.top, 4)

                    if !st.network_online {
                        Text("Network offline — sync paused automatically")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    } else if st.pause_on_metered && st.network_metered {
                        Text("Metered / Low Data Mode — sync paused")
                            .font(.caption2)
                            .foregroundStyle(.orange)
                    }
                }

                HStack {
                    if st.isSetupUnfinished {
                        Button("Finish Setup…") {
                            vm.finishSetup()
                            openDashboard()
                        }
                        .buttonStyle(.borderedProminent)
                    } else {
                        Button(st.paused ? "Resume" : "Pause") { vm.togglePause() }
                        Button("Sync Now") { vm.syncNow() }.disabled(st.paused)
                    }
                    Spacer()
                    Button("Dashboard…") {
                        openDashboard()
                    }
                }
            } else if vm.needsSetup {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Welcome to Gdrox").font(.subheadline).bold()
                    Text("No Google account is set up on this Mac yet. Sign in to pick a sync folder and start syncing.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
                HStack {
                    Button("Set Up Gdrox…") {
                        vm.showOnboarding = true
                        openDashboard()
                    }
                    .buttonStyle(.borderedProminent)
                    Spacer()
                }
            } else if vm.isGeneratingReport {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text("Working on '\(vm.selectedProfileID)' (scanning Google Drive can take a while)…")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            } else if vm.isStartingAgent || vm.isLoading {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text("Refreshing status & connecting to agent for '\(vm.selectedProfileID)'…")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                HStack {
                    Spacer()
                    Button("Dashboard…") {
                        openDashboard()
                    }
                }
            } else if vm.selectedProfileUnfinished {
                Text("Setup not finished for '\(vm.selectedProfileID)': choose a sync folder.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                HStack {
                    Button("Finish Setup…") {
                        vm.finishSetup()
                        openDashboard()
                    }
                    .buttonStyle(.borderedProminent)
                    Spacer()
                    Button("Dashboard…") {
                        openDashboard()
                    }
                }
            } else {
                Text("Agent not running for '\(vm.selectedProfileID)'.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                if let err = vm.lastError {
                    Text(err).font(.caption2).foregroundStyle(.red).lineLimit(3)
                }
                HStack {
                    Button("Start Agent") { vm.startAgentForSelectedProfile() }
                        .buttonStyle(.borderedProminent)
                    Button("Retry") { vm.refreshAll() }
                    Spacer()
                    Button("Dashboard…") {
                        openDashboard()
                    }
                }
            }

            Divider()
            HStack {
                Button("Quit Gdrox") { quitGdrox(vm: vm) }
                Spacer()
                Button("Refresh") { vm.refreshAll() }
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
                    Text("Gdrox — Google Drive Sync").font(.title3).bold()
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
                    Picker("Profile", selection: $vm.selectedProfileID) {
                        ForEach(vm.profiles) { p in
                            Text("\(p.profile_id) (\(p.account_email ?? "unauthenticated"))")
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
                    Label("Add Account", systemImage: "person.badge.plus")
                }
                Button("Refresh") { vm.refreshAll() }
            }
            .padding()
            .sheet(isPresented: $vm.showOnboarding) {
                OnboardingSheet(vm: vm)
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
                    Button("Restart agent") { vm.restartAgent() }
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
                        AttentionRow(item: item, showProfile: false) { vm.review(item) }
                    }
                }
                .padding(.horizontal)
                .padding(.bottom, 6)
            }

            TabView(selection: $vm.dashboardTab) {
                StatusQueueTab(vm: vm)
                    .tabItem { Label("Status & Queue", systemImage: "gauge") }
                    .tag(DashboardTab.status)
                SelectiveSyncTab(vm: vm)
                    .tabItem { Label("Folders", systemImage: "folder") }
                    .tag(DashboardTab.folders)
                ConflictsTab(vm: vm)
                    .tabItem { Label("Conflicts", systemImage: "exclamationmark.triangle") }
                    .tag(DashboardTab.conflicts)
                DisambiguatedTab(vm: vm)
                    .tabItem {
                        Label(
                            vm.disambiguatedItems.isEmpty ? "Duplicate Names" : "Duplicates (\(vm.disambiguatedItems.count))",
                            systemImage: "doc.on.doc"
                        )
                    }
                    .tag(DashboardTab.duplicates)
                JournalTab(vm: vm)
                    .tabItem { Label("Journal (45d)", systemImage: "list.bullet.rectangle") }
                    .tag(DashboardTab.journal)
                HoldingTab(vm: vm)
                    .tabItem { Label("Holding (30d)", systemImage: "archivebox") }
                    .tag(DashboardTab.holding)
                SafetyGateTab(vm: vm)
                    .tabItem { Label("Safety Gate", systemImage: "shield.lefthalf.filled") }
                    .tag(DashboardTab.safetyGate)
                SettingsTab(vm: vm)
                    .tabItem { Label("Settings", systemImage: "gearshape") }
                    .tag(DashboardTab.settings)
                AboutTab(vm: vm)
                    .tabItem { Label("About", systemImage: "info.circle") }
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
        ScrollView {
            VStack(alignment: .leading, spacing: 12) {
                if let st = vm.status {
                    GroupBox("Profile & Queue") {
                        Grid(alignment: .leading, horizontalSpacing: 16, verticalSpacing: 6) {
                            GridRow { Text("Account:").bold(); Text(st.account_email ?? "-") }
                            GridRow { Text("Sync Root:").bold(); Text(st.sync_root ?? "-") }
                            GridRow { Text("Sync Mode:").bold(); Text(st.sync_mode) }
                            GridRow {
                                Text("State:").bold()
                                HStack(spacing: 6) {
                                    Text(st.idleReason ?? vm.liveActivityPhase ?? "Up to date")
                                    if !st.paused && vm.liveActivityPhase != nil {
                                        ProgressView().controlSize(.small)
                                    }
                                }
                            }
                            GridRow {
                                Text("Last Sync:").bold()
                                Text(st.last_sync_pst ?? (st.idleReason != nil ? "Not yet run" : "Refreshing initial status…"))
                            }
                            GridRow { Text("Active Transfers:").bold(); Text("\(st.queue.active_transfers)") }
                            GridRow {
                                Text("Queued Downloads:").bold()
                                Text("\(st.queue.queued_downloads) items (\(formatByteCount(st.queue.queued_download_bytes)))")
                            }
                            GridRow {
                                Text("Queued Uploads:").bold()
                                Text("\(st.queue.queued_uploads) items (\(formatByteCount(st.queue.queued_upload_bytes)))")
                            }
                            GridRow { Text("Open Conflicts:").bold(); Text("\(st.open_conflicts)") }
                            GridRow { Text("Held Items (30d):").bold(); Text("\(st.held_count)") }
                            GridRow { Text("Pending Safety Holds:").bold(); Text("\(st.pending_safety_holds)") }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(6)
                    }

                    if st.isSetupUnfinished {
                        HStack {
                            Text("Choose a sync folder to start syncing this account.")
                                .foregroundStyle(.secondary)
                            Button("Finish Setup…") { vm.finishSetup() }
                                .buttonStyle(.borderedProminent)
                        }
                    } else {
                        HStack {
                            Button(st.paused ? "Resume Sync" : "Pause Sync") { vm.togglePause() }
                            Button("Sync Now") { vm.syncNow() }.disabled(st.paused)
                            if st.sync_mode == "DryRunPendingReview" {
                                Button("Generate Dry-Run Report") { vm.generateDryRunReport() }
                                    .help("Scans Google Drive and the sync folder; can take a while on a large Drive")
                                if vm.report != nil {
                                    Button("Approve Read-Only") { vm.approveInitialReport(enableWrite: false) }
                                        .buttonStyle(.borderedProminent)
                                }
                            } else {
                                Button("Dry-Run Diff Report") { vm.loadDryRunReport() }
                            }
                            if st.sync_mode == "ReadOnly" {
                                Button("Enable Write Mode") { vm.setWriteMode(enabled: true) }
                                    .help("Allow uploading new local files, edits, moves, and Safety-Gated Drive Trash")
                            } else if st.sync_mode == "ReadWrite" {
                                Button("Switch to Read-Only") { vm.setWriteMode(enabled: false) }
                            }
                        }

                        SyncWorkersPanel(queue: st.queue, paused: st.paused)
                    }
                } else if vm.needsSetup {
                    GroupBox("Welcome to Gdrox") {
                        VStack(alignment: .leading, spacing: 8) {
                            Text("No Google account is set up on this Mac yet. Add an account to sign in with Google, choose a sync folder, and start syncing.")
                                .foregroundStyle(.secondary)
                                .fixedSize(horizontal: false, vertical: true)
                            Button {
                                vm.showOnboarding = true
                            } label: {
                                Label("Add Account…", systemImage: "person.badge.plus")
                            }
                            .buttonStyle(.borderedProminent)
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(6)
                    }
                } else if vm.isGeneratingReport {
                    HStack(spacing: 8) {
                        ProgressView().controlSize(.small)
                        Text("Working on '\(vm.selectedProfileID)' (scanning Google Drive can take a while)…")
                            .foregroundStyle(.secondary)
                    }
                    .padding(.vertical, 8)
                } else if vm.isStartingAgent || vm.isLoading {
                    HStack(spacing: 8) {
                        ProgressView().controlSize(.small)
                        Text("Starting agent & refreshing status for '\(vm.selectedProfileID)'…")
                            .foregroundStyle(.secondary)
                    }
                    .padding(.vertical, 8)
                } else if vm.selectedProfileUnfinished {
                    HStack {
                        Text("Choose a sync folder to start syncing this account.")
                            .foregroundStyle(.secondary)
                        Button("Finish Setup…") { vm.finishSetup() }
                            .buttonStyle(.borderedProminent)
                    }
                    .padding(.vertical, 8)
                } else {
                    HStack(spacing: 10) {
                        Text("Agent is not currently running for '\(vm.selectedProfileID)'.")
                            .foregroundStyle(.secondary)
                        Button("Start Agent") { vm.startAgentForSelectedProfile() }
                            .buttonStyle(.borderedProminent)
                        Button("Retry") { vm.refreshAll() }
                    }
                }

                if let rep = vm.report {
                    GroupBox("Dry-Run Plan Report (Zero Writes Executed)") {
                        VStack(alignment: .leading, spacing: 4) {
                            Text("Adopt identical: \(rep.adopt_count)")
                            Text("Download: \(rep.download_count) items (\(formatByteCount(rep.download_bytes)))")
                            Text("Local-only (Write Mode): \(rep.upload_count) items (\(formatByteCount(rep.upload_bytes)))")
                            Text("Conflicts (both preserved): \(rep.conflict_count)")
                            Text("Name disambiguations: \(rep.disambiguation_count)")
                            Text("Ignored / skipped: \(rep.skipped_count)")
                            if !rep.actions.isEmpty {
                                DisclosureGroup("Planned actions (\(rep.action_count))") {
                                    ScrollView {
                                        LazyVStack(alignment: .leading, spacing: 1) {
                                            ForEach(Array(rep.actions.enumerated()), id: \.offset) { _, line in
                                                Text(line).font(.system(.caption2, design: .monospaced))
                                                    .textSelection(.enabled)
                                            }
                                            if rep.action_count > UInt64(rep.actions.count) {
                                                Text("… and \(rep.action_count - UInt64(rep.actions.count)) more (gdrox report --limit N shows all)")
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

                Toggle("Start Gdrox Supervisor at Login (SMAppService)", isOn: Binding(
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
            ? "Rate limited · retry in \(queue.rate_limited_secs)s"
            : "Quota \(queue.quota_used_percent)% used"
        return Label(text, systemImage: limited ? "hourglass" : "gauge.with.dots.needle.33percent")
            .font(.caption)
            .foregroundStyle(limited ? Color.orange : Color.secondary)
            .help(limited
                ? "Google Drive asked Gdrox to slow down; transfers resume automatically."
                : "Share of this profile's per-minute Google Drive API budget in use. Not throttled.")
    }

    var body: some View {
        GroupBox {
            VStack(alignment: .leading, spacing: 10) {
                HStack(spacing: 10) {
                    Label("Sync Workers", systemImage: "cpu")
                        .font(.headline)
                    Spacer()
                    quotaPill
                    workerCountPill(
                        icon: "arrow.down.circle.fill",
                        label: "\(activeDownloads)/\(downloadCap) DL",
                        active: activeDownloads > 0,
                        tint: .blue
                    )
                    workerCountPill(
                        icon: "arrow.up.circle.fill",
                        label: "\(activeUploads)/\(uploadCap) UL",
                        active: activeUploads > 0,
                        tint: .green
                    )
                }

                workerPoolSection(
                    title: "Download Workers",
                    direction: "download",
                    capacity: downloadCap,
                    activeCount: activeDownloads,
                    tint: .blue,
                    activeIcon: "arrow.down.circle.fill",
                    idleIcon: "arrow.down.circle"
                )

                Divider()

                workerPoolSection(
                    title: "Upload Workers",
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
                Text(activeCount == 0 ? (paused ? "Paused" : "Idle") : "\(activeCount) active")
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
                        idleIcon: idleIcon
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
                Text(formatByteCount(worker.size_bytes))
                    .font(.caption2.monospacedDigit())
                    .foregroundStyle(.secondary)
            } else {
                Text(paused ? "Paused" : "Idle")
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
        .help(worker?.rel_path ?? "Worker #\(slot) idle")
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
        VStack(alignment: .leading, spacing: 8) {
            if !vm.sharedDrives.isEmpty {
                GroupBox("Google Shared Drives (per-drive feed; quiet drives polled less often)") {
                    VStack(alignment: .leading, spacing: 6) {
                        ForEach(vm.sharedDrives) { drive in
                            HStack(spacing: 8) {
                                Image(systemName: "externaldrive.connected.to.line.below")
                                    .foregroundStyle(drive.enabled ? .blue : .secondary)
                                VStack(alignment: .leading, spacing: 1) {
                                    Text(drive.name).bold()
                                    Text("ID: \(drive.drive_id) • Last polled: \(drive.last_polled_pst ?? "never")")
                                        .font(.caption2)
                                        .foregroundStyle(.secondary)
                                }
                                Spacer()
                                if drive.enabled {
                                    Button("Poll Now") {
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
                TextField("Filter folders or subdirectories…", text: $searchText)
                    .textFieldStyle(.roundedBorder)
                Text("Select at any folder or subdirectory level")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            if vm.folderTree.isEmpty {
                ContentUnavailableView(
                    "No Folders Cached",
                    systemImage: "folder",
                    description: Text("Run `gdrox config` to index Drive folders, then refresh.")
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
                        Text("Saving folder selection changes…")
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
                        Text(
                            count == 1
                                ? "1 folder changed — click Save to apply."
                                : "\(count) folders changed — click Save to apply."
                        )
                        .font(.caption)
                        .fontWeight(.medium)
                    } else {
                        Text("Changes are staged locally until you click Save.")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }

                    Spacer()

                    Button("Select All") { vm.setAllFolders(included: true) }
                        .disabled(vm.folderTree.isEmpty || vm.isSavingFolderSelections)
                    Button("Unselect All") { vm.setAllFolders(included: false) }
                        .disabled(vm.folderTree.isEmpty || vm.isSavingFolderSelections)

                    Button("Cancel") {
                        vm.cancelFolderSelectionChanges()
                    }
                    .disabled(!vm.hasUnsavedFolderChanges || vm.isSavingFolderSelections)

                    Button("Save") {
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
                    Text(node.name).fontWeight(syncStatus.hasSyncedContent ? .semibold : .regular)
                    Text(statusBadgeText)
                        .font(.caption2)
                        .padding(.horizontal, 6)
                        .padding(.vertical, 1)
                        .background(indicatorColor.opacity(0.15))
                        .foregroundStyle(indicatorColor)
                        .clipShape(Capsule())
                    if isUnsavedChanged {
                        Text("Unsaved")
                            .font(.caption2)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 1)
                            .background(Color.purple.opacity(0.16))
                            .foregroundStyle(.purple)
                            .clipShape(Capsule())
                    }
                }
                Text("\(node.total_files) files • \(formatByteCount(node.total_bytes))")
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
                            ? "Syncing (\(node.pending_changes))"
                            : "Syncing…"
                    )
                    .font(.caption2)
                    .fontWeight(.medium)
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 3)
                .background(Color.teal.opacity(0.16))
                .foregroundStyle(.teal)
                .clipShape(Capsule())
                .help("Actively syncing pending changes in this folder or its subfolders.")
            } else if node.pending_changes > 0 {
                HStack(spacing: 4) {
                    Image(systemName: "clock.arrow.circlepath")
                        .font(.system(size: 10, weight: .semibold))
                    Text(
                        node.pending_changes == 1
                            ? "1 pending"
                            : "\(node.pending_changes) pending"
                    )
                    .font(.caption2)
                    .fontWeight(.medium)
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 3)
                .background(Color.orange.opacity(0.16))
                .foregroundStyle(.orange)
                .clipShape(Capsule())
                .help("\(node.pending_changes) pending sync change(s) in this folder or its subfolders.")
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
            return "Synced"
        case let .partial(count):
            if effectiveIncluded {
                return "Partial"
            }
            return count == 1 ? "1 synced subfolder" : "\(count) synced subfolders"
        case .notSynced:
            return (!isUnsavedChanged && node.rule == "detached") ? "Detached" : "Excluded"
        }
    }

    private var checkboxHelpText: String {
        switch syncStatus {
        case .synced:
            return "Selected — click to unselect this folder and its subfolders (staged until Save)."
        case let .partial(count):
            if effectiveIncluded {
                return "Partially selected based on subfolders (cannot be toggled directly — expand to change subfolders)."
            }
            return "Partially selected (\(count) synced subfolder(s); cannot be toggled directly — expand to change subfolders)."
        case .notSynced:
            return "Unselected — click to select this folder and its subfolders (staged until Save)."
        }
    }
}

struct ConflictsTab: View {
    @ObservedObject var vm: GdroxViewModel

    var body: some View {
        if vm.conflicts.isEmpty {
            ContentUnavailableView(
                "No Sync Conflicts",
                systemImage: "checkmark.circle",
                description: Text("When local and Google Drive edits collide, both versions are preserved here for review.")
            )
        } else {
            List(vm.conflicts) { conflict in
                VStack(alignment: .leading, spacing: 6) {
                    HStack {
                        Text("Conflict #\(conflict.id) [\(conflict.status)] — \(conflict.kind)")
                            .bold()
                        Spacer()
                        if conflict.status == "open" {
                            if conflict.kind == "edit_vs_delete" {
                                Button("Keep Edited File") { vm.resolveConflict(id: conflict.id, resolution: "keep_both") }
                                    .controlSize(.small)
                                Button("Delete Again", role: .destructive) {
                                    vm.resolveConflict(id: conflict.id, resolution: "delete_again")
                                }
                                .controlSize(.small)
                                .help("Move the preserved file to Local Holding and Google Drive Trash via Safety Gate")
                            } else {
                                Button("Open Both") { openBoth(conflict) }
                                    .controlSize(.small)
                                Button("Keep Both") { vm.resolveConflict(id: conflict.id, resolution: "keep_both") }
                                    .controlSize(.small)
                                Button("Keep Remote") { vm.resolveConflict(id: conflict.id, resolution: "keep_remote") }
                                    .controlSize(.small)
                                Button("Keep Local") { vm.resolveConflict(id: conflict.id, resolution: "keep_local") }
                                    .controlSize(.small)
                                    .buttonStyle(.borderedProminent)
                            }
                        }
                    }
                    Text("Detected: \(conflict.detected_at_pst)")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    if let orig = conflict.original_path {
                        Text("Remote / original: \(orig)").font(.caption2).foregroundStyle(.secondary)
                    }
                    if let copy = conflict.conflicted_copy_path {
                        Text("Local copy: \(copy)").font(.caption2).foregroundStyle(.secondary)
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
    private let commonActions: [(String, String)] = [
        ("All Actions", ""),
        ("Downloads (new)", "download_new"),
        ("Downloads (replace)", "download_replace"),
        ("Restored after local delete", "restore_deleted"),
        ("Uploads (new)", "upload_new"),
        ("Uploads (update)", "upload_update"),
        ("Drive Trash", "trash_remote"),
        ("Local Holding", "hold_local"),
        ("Conflicts", "conflict_edit_edit"),
        ("Safety Holds", "safety_hold_approved"),
        ("Stub Exports", "export_offline_copy"),
    ]

    var body: some View {
        VStack(spacing: 8) {
            HStack(spacing: 8) {
                Picker("Window", selection: $vm.journalDays) {
                    Text("24h").tag(1)
                    Text("7 days").tag(7)
                    Text("30 days").tag(30)
                    Text("45 days").tag(45)
                }
                .frame(width: 140)
                .onChange(of: vm.journalDays) { _, _ in vm.applyJournalFilters() }

                Picker("Action", selection: $vm.journalActionFilter) {
                    ForEach(commonActions, id: \.1) { label, val in
                        Text(label).tag(val)
                    }
                }
                .frame(width: 190)
                .onChange(of: vm.journalActionFilter) { _, _ in vm.applyJournalFilters() }

                TextField("Filter by path or detail…", text: $vm.journalPathFilter)
                    .textFieldStyle(.roundedBorder)
                    .onSubmit { vm.applyJournalFilters() }

                Button("Filter") { vm.applyJournalFilters() }
                if !vm.journalActionFilter.isEmpty || !vm.journalPathFilter.isEmpty || vm.journalDays != 45 {
                    Button("Reset") {
                        vm.journalDays = 45
                        vm.journalActionFilter = ""
                        vm.journalPathFilter = ""
                        vm.applyJournalFilters()
                    }
                }
            }

            List(vm.activityLog) { entry in
                HStack {
                    Text(entry.timestamp_pst).font(.system(.caption, design: .monospaced)).frame(width: 170, alignment: .leading)
                    Text(entry.action).bold().frame(width: 140, alignment: .leading)
                    Text(entry.outcome).font(.caption).frame(width: 75, alignment: .leading)
                    VStack(alignment: .leading, spacing: 1) {
                        Text(entry.rel_path ?? entry.detail ?? "-").lineLimit(1)
                        if entry.rel_path != nil, let detail = entry.detail, !detail.isEmpty {
                            Text(detail).font(.caption).foregroundStyle(.secondary).lineLimit(2)
                        }
                    }
                    .help(entry.detail ?? "")
                    Spacer()
                    if let b = entry.bytes {
                        Text(formatByteCount(b)).font(.caption).foregroundStyle(.secondary)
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
        Group {
            if vm.heldItems.isEmpty {
                ContentUnavailableView(
                    "Holding Area Is Empty",
                    systemImage: "archivebox",
                    description: Text("Items removed remotely are kept safely here for 30 days so you can restore or permanently delete them.")
                )
            } else {
                VStack(spacing: 0) {
                HStack {
                    Label("Holding uses \(formatByteCount(heldTotalBytes)) on this Mac", systemImage: "internaldrive")
                        .font(.headline)
                    Text("\(vm.heldItems.count) item(s)")
                        .foregroundStyle(.secondary)
                    Spacer()
                    Button("Empty Holding…", role: .destructive) { confirmEmpty = true }
                }
                .padding(8)
                List(vm.heldItems) { item in
                    HStack {
                        VStack(alignment: .leading) {
                            Text(item.original_path).bold()
                            Text("\(formatByteCount(item.size_bytes)) • held \(item.held_at_pst) • expires \(item.expires_at_pst) • \(item.reason)")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        Spacer()
                        HStack(spacing: 8) {
                            Button("Restore") { vm.restoreHeldItem(id: item.id) }
                            Button("Delete", role: .destructive) {
                                itemPendingDelete = item
                            }
                        }
                    }
                }
                }
            }
        }
        .alert("Empty the Holding Area?", isPresented: $confirmEmpty) {
            Button("Cancel", role: .cancel) {}
            Button("Delete All Permanently", role: .destructive) { vm.emptyHolding() }
        } message: {
            Text("This permanently deletes all \(vm.heldItems.count) held item(s) (\(formatByteCount(heldTotalBytes))) from this Mac. Some may exist nowhere else. This cannot be undone.")
        }
        .alert(
            "Permanently Delete Held Item?",
            isPresented: Binding(
                get: { itemPendingDelete != nil },
                set: { if !$0 { itemPendingDelete = nil } }
            ),
            presenting: itemPendingDelete
        ) { item in
            Button("Cancel", role: .cancel) { itemPendingDelete = nil }
            Button("Delete Permanently", role: .destructive) {
                let id = item.id
                itemPendingDelete = nil
                vm.deleteHeldItem(id: id)
            }
        } message: { item in
            Text("This will permanently remove \"\(item.original_path)\" (\(formatByteCount(item.size_bytes))) from the local holding area. This cannot be undone.")
        }
    }

    private var heldTotalBytes: UInt64 { vm.heldItems.reduce(0) { $0 + $1.size_bytes } }
}

struct SafetyGateTab: View {
    @ObservedObject var vm: GdroxViewModel
    @State private var expandedHoldIDs: Set<Int64> = []

    var body: some View {
        if vm.safetyHolds.isEmpty {
            ContentUnavailableView(
                "No Safety Gate Holds",
                systemImage: "checkmark.shield",
                description: Text("Mass deletions, top-level folder removals, stub deletions, and ransomware bursts pause here for your review.")
            )
        } else {
            List(vm.safetyHolds) { hold in
                VStack(alignment: .leading, spacing: 6) {
                    HStack {
                        Text("Hold #\(hold.id) [\(hold.status)] — \(hold.item_count) items (\(formatByteCount(hold.total_bytes)))")
                            .bold()
                        Text(directionLabel(hold.direction))
                            .font(.caption2)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(directionColor(hold.direction).opacity(0.15))
                            .foregroundStyle(directionColor(hold.direction))
                            .clipShape(Capsule())
                        Spacer()
                        if hold.status == "pending" {
                            Button(hold.direction.hasPrefix("upload_") ? "Keep Paused" : "Restore / Keep Files") {
                                vm.resolveSafetyHold(id: hold.id, approve: false)
                            }
                            .help(restoreHelp(hold.direction))
                        }
                        // An upload guard kept paused can still be allowed later (#125).
                        if hold.status == "pending" || (hold.status == "restored" && hold.direction.hasPrefix("upload_")) {
                            Button(approveButtonLabel(hold.direction)) {
                                vm.resolveSafetyHold(id: hold.id, approve: true)
                            }
                            .buttonStyle(.borderedProminent)
                        }
                    }
                    Text("Reason: \(hold.reason) • \(hold.created_at_pst)")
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
                        Button(isExpanded ? "Hide Full List" : "Review Full List (\(hold.item_count) items)") {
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

    /// What the Restore / Keep Paused button does for each hold type (#125).
    private func restoreHelp(_ dir: String) -> String {
        switch dir {
        case "local_to_remote":
            return "Nothing is trashed on Google Drive; the files deleted on this Mac download again."
        case "remote_to_local":
            return "The files stay on this Mac and Gdrox stops tracking them; in Write Mode they are uploaded to Google Drive again."
        case "upload_ransomware_guard", "upload_merge_guard":
            return "These files are not uploaded and stay paused without asking again (a change to the set asks again). You can still choose Allow Uploads later."
        default:
            return "Keeps the files and dismisses this hold."
        }
    }

    private func approveButtonLabel(_ dir: String) -> String {
        switch dir {
        case "local_to_remote": return "Move to Drive Trash"
        case "upload_ransomware_guard", "upload_merge_guard": return "Allow Uploads"
        default: return "Delete as Shown"
        }
    }

    private func directionLabel(_ dir: String) -> String {
        switch dir {
        case "local_to_remote": return "Mac → Google Drive Trash"
        case "remote_to_local": return "Google Drive → Local Holding"
        case "upload_ransomware_guard": return "Upload Guard (Ransomware)"
        case "upload_merge_guard": return "Upload into Excluded Folder"
        default: return dir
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
        Group {
            if vm.disambiguatedItems.isEmpty {
                ContentUnavailableView(
                    "No Duplicate / Disambiguated Names",
                    systemImage: "doc.on.doc",
                    description: Text("When Drive has sibling items with identical or case/Unicode-colliding names, Gdrox gives them stable local suffixes and lists them here so you can rename them cleanly.")
                )
            } else {
                List(vm.disambiguatedItems) { item in
                    HStack {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(item.local_name).bold()
                            Text("Drive name: \"\(item.drive_name)\" • Path: \(item.rel_path)")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        Spacer()
                        Button("Rename…") {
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
                Text("Rename Disambiguated Item").font(.headline)
                Text("Original Drive name: \(item.drive_name)").font(.caption).foregroundStyle(.secondary)
                Text("Current local path: \(item.rel_path)").font(.caption).foregroundStyle(.secondary)
                TextField("New filename", text: $newNameInput)
                    .textFieldStyle(.roundedBorder)
                HStack {
                    Spacer()
                    Button("Cancel") { itemToRename = nil }
                    Button("Rename on Mac & Drive") {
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
                        Text("Gdrox").font(.title2).bold()
                        Text("Two-way Google Drive sync for macOS.")
                            .foregroundStyle(.secondary)
                    }
                }

                GroupBox("Versions") {
                    Grid(alignment: .leading, horizontalSpacing: 14, verticalSpacing: 6) {
                        GridRow {
                            Text("App").foregroundStyle(.secondary)
                            Text(vm.buildInfo.displayText).textSelection(.enabled)
                        }
                        GridRow {
                            Text("Agent (\(vm.selectedProfileID))").foregroundStyle(.secondary)
                            Text(vm.aboutAgent.displayText).textSelection(.enabled)
                        }
                        GridRow {
                            Text("IPC protocol").foregroundStyle(.secondary)
                            Text("\(GdroxProtocol.version)")
                        }
                        GridRow {
                            Text("macOS").foregroundStyle(.secondary)
                            Text(ProcessInfo.processInfo.operatingSystemVersionString)
                        }
                        GridRow {
                            Text("Architecture").foregroundStyle(.secondary)
                            Text(GdroxDiagnostics.currentArchitecture)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(6)
                    if let warning = vm.aboutAgent.warning(app: vm.buildInfo) {
                        HStack {
                            Text(warning).font(.caption).foregroundStyle(.orange)
                            Spacer()
                            Button("Restart agent") { vm.restartAgent() }
                                .controlSize(.small)
                                .disabled(vm.isStartingAgent)
                        }
                        .padding(.horizontal, 6)
                    }
                    HStack {
                        Button(copied ? "Copied" : "Copy diagnostics") {
                            let pb = NSPasteboard.general
                            pb.clearContents()
                            pb.setString(diagnostics, forType: .string)
                            copied = true
                        }
                        .help("Copies the versions, macOS version and architecture; never your account or paths.")
                        Button("Check agent again") { vm.refreshAboutAgent() }
                        Spacer()
                    }
                    .padding(6)
                }

                GroupBox("Links") {
                    VStack(alignment: .leading, spacing: 6) {
                        Link("Project repository", destination: GdroxAbout.repositoryURL)
                        Link("User guide", destination: GdroxAbout.userGuideURL)
                        Link("Report an issue", destination: GdroxAbout.reportIssueURL)
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(6)
                }

                GroupBox("Legal") {
                    VStack(alignment: .leading, spacing: 8) {
                        Text("Copyright 2026 The Gdrox Contributors.")
                        HStack(spacing: 4) {
                            Text("Licensed under the")
                            Link("Apache License 2.0", destination: GdroxAbout.licenseURL)
                        }
                        HStack(spacing: 4) {
                            Text("Third-party components use permissive licenses only (Apache-2.0, MIT, BSD and similar), checked by")
                            Link("cargo-deny", destination: GdroxAbout.thirdPartyPolicyURL)
                        }
                        .fixedSize(horizontal: false, vertical: true)
                        if let notice {
                            DisclosureGroup("NOTICE") {
                                Text(notice).font(.caption).textSelection(.enabled)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                            }
                        }
                        if let trademarks {
                            DisclosureGroup("Trademark policy") {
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
        // Scrolls instead of clipping when the window is shorter than the settings (#197).
        ScrollView {
        VStack(alignment: .leading, spacing: 14) {
            AccountSettingsBox(vm: vm)

            GroupBox("Network & Power Status (Live macOS Sensing)") {
                if let st = vm.status {
                    Grid(alignment: .leading, horizontalSpacing: 16, verticalSpacing: 6) {
                        GridRow {
                            Text("Network:").bold()
                            Text(st.network_online ? (st.network_metered ? "Online (Metered / Low Data Mode)" : "Online") : "Offline")
                        }
                        GridRow {
                            Text("Power:").bold()
                            Text(st.on_battery ? "Battery Power (reduced poll cadence)" : "AC Power")
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(6)
                } else {
                    Text("Connect to an active profile agent to inspect live host status.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .padding(6)
                }
            }

            GroupBox("Bandwidth, Metered Network & Display Timezone") {
                VStack(alignment: .leading, spacing: 10) {
                    Toggle("Pause sync automatically on metered or Low Data Mode networks", isOn: $pauseOnMetered)

                    HStack {
                        Toggle("Limit download speed (KiB/s):", isOn: $downloadLimitEnabled)
                            .frame(width: 240, alignment: .leading)
                        TextField("KiB/s", text: $downloadKBpsText)
                            .textFieldStyle(.roundedBorder)
                            .frame(width: 110)
                            .disabled(!downloadLimitEnabled)
                    }

                    HStack {
                        Toggle("Limit upload speed (KiB/s):", isOn: $uploadLimitEnabled)
                            .frame(width: 240, alignment: .leading)
                        TextField("KiB/s", text: $uploadKBpsText)
                            .textFieldStyle(.roundedBorder)
                            .frame(width: 110)
                            .disabled(!uploadLimitEnabled)
                    }

                    HStack(spacing: 8) {
                        Text("Display timezone:")
                            .frame(width: 240, alignment: .leading)
                        Picker("", selection: $selectedTimezone) {
                            ForEach(availableTimezones, id: \.self) { tz in
                                Text(tz).tag(tz)
                            }
                        }
                        .labelsHidden()
                        .frame(maxWidth: 230)
                        Button("Use System") {
                            selectedTimezone = TimeZone.current.identifier
                        }
                        .controlSize(.small)
                        .help("Set to this Mac's current timezone (\(TimeZone.current.identifier)).")
                    }

                    HStack {
                        Toggle("Debug API logging (every Drive call; tokens redacted)", isOn: $debugAPILogging)
                        Spacer()
                        Button("Show Agent Log") {
                            let log = GdroxAgentFiles.agentLogURL(profileID: vm.selectedProfileID)
                            if FileManager.default.fileExists(atPath: log.path) {
                                NSWorkspace.shared.open(log)
                            } else {
                                vm.bannerMessage = "No agent log yet for '\(vm.selectedProfileID)'."
                            }
                        }
                        .controlSize(.small)
                        .help("Opens ~/Library/Logs/Gdrox/agent-<profile>.log in Console.")
                    }

                    let dl = BandwidthCapInput(enabled: downloadLimitEnabled, text: downloadKBpsText)
                    let ul = BandwidthCapInput(enabled: uploadLimitEnabled, text: uploadKBpsText)
                    let capsValid = dl != .invalid && ul != .invalid
                    HStack {
                        Button("Apply Settings") {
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
                            Text("Changes apply immediately to the running agent without restarting.")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        } else {
                            Text("Enter a speed limit as a whole number of KiB/s above 0, or turn the limit off.")
                                .font(.caption)
                                .foregroundStyle(.red)
                        }
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(6)
            }

            GroupBox("macOS Login Item (SMAppService)") {
                Toggle("Start Gdrox Supervisor automatically at Login", isOn: Binding(
                    get: { vm.supervisorRegistered },
                    set: { vm.toggleSupervisor(enable: $0) }
                ))
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(6)
            }

            GroupBox("Software Updates") {
                VStack(alignment: .leading, spacing: 6) {
                    HStack {
                        Text("Current version: \(vm.buildInfo.displayText)").font(.caption)
                        Spacer()
                        Button("Check for Updates") { vm.checkForUpdates() }
                    }
                    if let msg = vm.updateStatusMessage {
                        Text(msg).font(.caption2).foregroundStyle(.secondary)
                    }
                    if let upd = vm.availableUpdate,
                       (try? UpdateManifestValidator.validateDownloadURL(upd.download_url)) != nil {
                        HStack {
                            Text("SHA-256: \(upd.sha256.prefix(16))…").font(.system(.caption2, design: .monospaced))
                            Spacer()
                            Button("Download and Verify") { vm.downloadUpdate(upd) }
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
    case oauth = "Google OAuth (Browser)"
    case serviceAccount = "Service Account Key (JSON)"
    var id: String { rawValue }
}

/// Sync folder and account removal for the selected profile; works without a running agent.
private struct AccountSettingsBox: View {
    @ObservedObject var vm: GdroxViewModel
    @State private var confirmRemove = false

    var body: some View {
        let profile = vm.profiles.first { $0.profile_id == vm.selectedProfileID }
        GroupBox("Account") {
            VStack(alignment: .leading, spacing: 8) {
                Text("\(vm.selectedProfileID) • \(profile?.account_email ?? "not signed in")")
                HStack {
                    Text("Sync folder: \(profile?.sync_root ?? "not set")")
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                    Spacer()
                    Button("Change Folder…") {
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
                Text("Changing the folder pauses sync and asks for a new dry-run review. Files stay in the old folder.")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                HStack {
                    Spacer()
                    Button("Remove Account…", role: .destructive) { confirmRemove = true }
                        .disabled(profile == nil || vm.isGeneratingReport)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(6)
        }
        .confirmationDialog(
            "Remove account '\(vm.selectedProfileID)'?",
            isPresented: $confirmRemove
        ) {
            Button("Remove Account", role: .destructive) { vm.removeAccount(profileID: vm.selectedProfileID) }
        } message: {
            Text("Gdrox stops syncing it and forgets its settings, sync history and sign-in. Files in the sync folder and on Google Drive are not deleted.")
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
        VStack(alignment: .leading, spacing: 14) {
            Text("Add Google Drive Account").font(.title3).bold()
            Text("Each account runs in an isolated Gdrox profile with its own database, lock, Keychain namespace, and sync folder.")
                .font(.caption)
                .foregroundStyle(.secondary)

            GroupBox("1. Profile Name & Authentication Method") {
                VStack(alignment: .leading, spacing: 10) {
                    HStack {
                        Text("Profile ID:").frame(width: 90, alignment: .leading)
                        TextField("e.g. personal or work", text: $profileName)
                            .textFieldStyle(.roundedBorder)
                    }

                    Picker("Auth Method:", selection: $authMethod) {
                        ForEach(OnboardingAuthMethod.allCases) { method in
                            Text(method.rawValue).tag(method)
                        }
                    }
                    .pickerStyle(.segmented)

                    switch authMethod {
                    case .oauth:
                        HStack {
                            Button("Sign in with Google") {
                                vm.runOnboardingSignIn(profileID: profileName)
                            }
                            .buttonStyle(.borderedProminent)
                            .disabled(!profileValid || vm.onboardingBusy)
                            Spacer()
                        }
                        Text("1–16 lowercase letters, digits, '-' or '_'. Opens your browser directly for one-click OAuth 2.0 PKCE.")
                            .font(.caption2)
                            .foregroundStyle(.secondary)

                    case .serviceAccount:
                        HStack {
                            Text("JSON Key:").frame(width: 90, alignment: .leading)
                            TextField("Select a Google Cloud service account .json key…", text: $serviceAccountKeyPath)
                                .textFieldStyle(.roundedBorder)
                            Button("Choose…") {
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
                            Text("Subject:").frame(width: 90, alignment: .leading)
                            TextField("Optional Workspace user email (domain-wide delegation)", text: $serviceAccountSubject)
                                .textFieldStyle(.roundedBorder)
                        }
                        HStack {
                            Button("Connect with Service Account") {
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
                        Text("Stored securely in macOS Keychain. Without domain-wide delegation, share target folders or Shared Drives with the service account email.")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    }
                }
                .padding(6)
            }

            GroupBox("2. Local Sync Directory (Dry-Run First)") {
                VStack(alignment: .leading, spacing: 8) {
                    HStack {
                        TextField("Choose an APFS folder (may be non-empty)…", text: $syncRootPath)
                            .textFieldStyle(.roundedBorder)
                        Button("Choose…") {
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
                        Button("Save Folder & Start Agent") {
                            attemptedSyncRoot = syncRootPath
                            vm.runOnboardingConfigure(profileID: profileName, syncRoot: syncRootPath)
                        }
                        .disabled(!profileValid || syncRootPath.isEmpty || vm.onboardingBusy)
                        if vm.onboardingBusy {
                            ProgressView().controlSize(.small)
                        }
                    }
                    Text("Sync starts paused. Generate and approve the dry-run report on the Status tab, then resume. Zero writes happen before that.")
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
                Button("Done") {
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
