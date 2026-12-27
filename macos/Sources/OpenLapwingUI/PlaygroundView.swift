import AppKit
import Foundation
import LapwingClient
import SwiftUI

struct PlaygroundView: View {
    @EnvironmentObject private var model: DashboardModel
    @Environment(\.colorScheme) private var scheme

    private enum Mode: String, CaseIterable, Identifiable {
        case chat, responses, image, audio, video, mcp, models
        var id: String { rawValue }
        var title: String {
            switch self {
            case .chat: return "Chat"
            case .responses: return "Responses"
            case .image: return "Image"
            case .audio: return "Audio"
            case .video: return "Video"
            case .mcp: return "MCP"
            case .models: return "Models"
            }
        }
    }

    private enum AudioSubMode: String, CaseIterable, Identifiable {
        case tts, stt, music
        var id: String { rawValue }
        var title: String {
            switch self {
            case .tts: return "TTS Speech"
            case .stt: return "STT Transcribe"
            case .music: return "Music Gen"
            }
        }
    }

    private enum AvailFilter: String, CaseIterable {
        case available, all, disabled
    }

    @State private var mode: Mode = .chat
    @State private var audioSub: AudioSubMode = .tts
    @State private var availFilter: AvailFilter = .available
    @State private var providerChip = "all"
    @State private var expandProviders = false
    @State private var modelSearch = ""
    @State private var selectedModel = "auto"

    // Parameters
    @State private var showParams = false
    @State private var temperature: Double = 0.7
    @State private var maxTokens = "4096"
    @State private var streamOutput = true
    @State private var systemPrompt = ""

    // Chat / Responses IO
    @State private var prompt = "hi"
    @State private var outputText = ""
    @State private var outputProvider = ""
    @State private var outputLatencyMS: Int?
    @State private var outputTokens = ""
    @State private var outputError = ""
    @State private var running = false
    @State private var activeTask: Task<Void, Never>?

    // Multimodal IO
    @State private var imgSize = "1024x1024"
    @State private var imgQuality = "standard"
    @State private var imgNegPrompt = ""
    @State private var imgRefURL = ""
    @State private var imgResult: ImageGenResult?

    @State private var ttsVoice = "alloy"
    @State private var ttsFormat = "mp3"
    @State private var ttsSpeed = "1.0"
    @State private var ttsInstructions = ""
    @State private var sttFilePath = ""
    @State private var sttLanguage = "en"
    @State private var pollingTaskID: String?
    @State private var musicTitle = ""
    @State private var musicStyle = ""
    @State private var musicDuration = "15"
    @State private var musicInstrumental = false

    @State private var videoDuration = "5"
    @State private var videoResolution = "720p"
    @State private var videoAspect = "16:9"

    @State private var mediaRawJSON = ""
    @State private var mediaStatus = ""
    @State private var showRawJSON = false

    // MCP Debugger
    @State private var mcpSelectedTool = "generate_image"
    @State private var mcpArgsJSON = "{\n  \"prompt\": \"A minimalist studio icon of a blue lapwing bird\"\n}"
    @State private var mcpResultJSON = ""

    // Models Preview
    @State private var modelsPreviewJSON = ""
    @State private var modelsPreviewFilter = ""
    @State private var cachedGatewayKey: String? = nil

    @State private var toast: (kind: ToastPillView.Kind, text: String)?

    private var gatewayBaseURL: String {
        "http://127.0.0.1:\(model.health?.listenPort ?? model.health?.port ?? model.config?.config.port ?? "8399")"
    }

    private var providerCounts: [(name: String, count: Int)] {
        var counts: [String: Int] = [:]
        for m in model.models {
            for p in (m.providers ?? []) {
                counts[p, default: 0] += 1
            }
        }
        return counts.sorted { $0.value == $1.value ? $0.key < $1.key : $0.value > $1.value }.map { ($0.key, $0.value) }
    }

    private var availableCount: Int {
        model.models.filter { $0.available ?? true }.count
    }

    private var disabledCount: Int {
        model.models.filter { !($0.available ?? true) }.count
    }

    private var filteredModels: [ModelEntry] {
        let q = modelSearch.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return model.models.filter { m in
            switch availFilter {
            case .available: if !(m.available ?? true) { return false }
            case .disabled: if (m.available ?? true) { return false }
            case .all: break
            }
            if providerChip != "all" {
                if !(m.providers ?? []).contains(providerChip) { return false }
            }
            if !q.isEmpty {
                return m.id.lowercased().contains(q)
                    || (m.providers ?? []).contains { $0.lowercased().contains(q) }
            }
            return true
        }
    }

    var body: some View {
        ZStack {
            VStack(alignment: .leading, spacing: 14) {
                headerRow
                switch mode {
                case .chat, .responses:
                    chatResponsesLayout
                case .image, .audio, .video:
                    multimodalLayout
                case .mcp:
                    mcpDebuggerLayout
                case .models:
                    modelsPreviewLayout
                }
            }
            .padding(24)
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)

            if let toast {
                VStack {
                    Spacer()
                    HStack {
                        Spacer()
                        ToastPillView(kind: toast.kind, text: toast.text) { self.toast = nil }
                    }
                    .padding(22)
                }
            }
        }
        .onAppear {
            if let def = model.config?.config.defaultModel, !def.isEmpty, selectedModel == "auto" {
                selectedModel = def
            }
            if let pm = model.pendingPlaygroundModel, !pm.isEmpty {
                selectedModel = pm
                model.pendingPlaygroundModel = nil
            }
            if let pmode = model.pendingPlaygroundMode?.lowercased(), let parsed = Mode(rawValue: pmode) {
                mode = parsed
                model.pendingPlaygroundMode = nil
            }
            Task {
                await model.fetchMediaTasks(reportError: false)
                if mode == .models { await loadModelsJSON() }
            }
        }
        .onChange(of: model.pendingPlaygroundModel) { _, newVal in
            if let pm = newVal, !pm.isEmpty {
                selectedModel = pm
                model.pendingPlaygroundModel = nil
            }
        }
        .onChange(of: model.pendingPlaygroundMode) { _, newVal in
            if let pmode = newVal?.lowercased(), let parsed = Mode(rawValue: pmode) {
                mode = parsed
                model.pendingPlaygroundMode = nil
            }
        }
        .onChange(of: mode) { _, newMode in
            if newMode == .models {
                Task { await loadModelsJSON() }
            } else if newMode == .mcp {
                Task { await model.fetchMCP(reportError: false) }
            }
        }
        .onChange(of: model.config?.config.apiKey) { _, _ in
            cachedGatewayKey = nil
        }
    }

    // MARK: - Header + 7-tab violet segmented bar

    private var headerRow: some View {
        HStack(alignment: .center, spacing: 12) {
            VStack(alignment: .leading, spacing: 4) {
                Text(model.t("playground.title", fallback: "Playground"))
                    .font(.system(size: 26, weight: .bold))
                    .foregroundStyle(LapwingTheme.text900(scheme))
                Text(model.t("playground.subtitle", fallback: "Test Gateway API: Chat / Responses / Image / Audio / Video / MCP / Models"))
                    .font(.system(size: 12.5))
                    .foregroundStyle(LapwingTheme.mutedText(scheme))
            }

            Spacer()

            HStack(spacing: 2) {
                ForEach(Mode.allCases) { m in
                    let active = mode == m
                    Button(localizedModeTitle(m)) { mode = m }
                        .buttonStyle(.plain)
                        .font(.system(size: 12, weight: active ? .semibold : .medium))
                        .foregroundStyle(active ? .white : LapwingTheme.text700(scheme))
                        .padding(.horizontal, 12)
                        .padding(.vertical, 6)
                        .background(
                            RoundedRectangle(cornerRadius: 8, style: .continuous)
                                .fill(active ? LapwingTheme.violet : Color.clear)
                        )
                }
            }
            .padding(3)
            .background(RoundedRectangle(cornerRadius: 11, style: .continuous).fill(LapwingTheme.panel(scheme)))
            .overlay(RoundedRectangle(cornerRadius: 11, style: .continuous).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
        }
    }

    // MARK: - Chat & Responses 2-Column Layout

    private var chatResponsesLayout: some View {
        HStack(alignment: .top, spacing: 16) {
            // Left Panel: Select Model + Parameters
            VStack(spacing: 0) {
                VStack(alignment: .leading, spacing: 10) {
                    // Header
                    HStack {
                        HStack(spacing: 6) {
                            Image(systemName: "gearshape")
                                .font(.system(size: 12.5))
                                .foregroundStyle(LapwingTheme.mutedText(scheme))
                            Text(model.t("playground.select_model_title", fallback: "Select Model"))
                                .font(.system(size: 13, weight: .bold))
                                .foregroundStyle(LapwingTheme.text900(scheme))
                        }
                        Spacer()
                        HStack(spacing: 4) {
                            Image(systemName: "bolt.fill")
                                .font(.system(size: 9.5))
                            Text(model.t("playground.auto_routing", fallback: "Auto Routing"))
                                .font(.system(size: 10.5, weight: .semibold))
                        }
                        .foregroundStyle(LapwingTheme.violetSoft)
                        .padding(.horizontal, 8)
                        .padding(.vertical, 3.5)
                        .background(Capsule().fill(LapwingTheme.tint100(LapwingTheme.violet500, scheme)))
                        .overlay(Capsule().strokeBorder(LapwingTheme.tint200(LapwingTheme.violet500, scheme), lineWidth: 0.75))
                    }

                    // 3-way Availability Filter
                    HStack(spacing: 2) {
                        availSegBtn(.available, "\(model.t("models.tab_available", fallback: "Available")) (\(disabledCount == 0 && model.modelsTotal > model.models.count ? model.modelsTotal : availableCount))", dotColor: LapwingTheme.emerald)
                        availSegBtn(.all, "\(model.t("models.tab_all", fallback: "All")) (\(model.modelsTotal > 0 ? model.modelsTotal : model.models.count))", dotColor: nil)
                        availSegBtn(.disabled, "\(model.t("models.tab_disabled", fallback: "Disabled")) (\(disabledCount))", dotColor: LapwingTheme.rose)
                    }
                    .padding(2)
                    .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.surface(scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))

                    // Provider chips (collapsible)
                    wrappedProviderChips

                    // Search input
                    HStack(spacing: 6) {
                        Image(systemName: "magnifyingglass")
                            .font(.system(size: 11.5))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                        TextField(model.t("playground.search_model_placeholder", fallback: "Search model or channel (e.g. gemini, claude, gcp)..."), text: $modelSearch)
                            .textFieldStyle(.plain)
                            .font(.system(size: 11.5))
                        if !modelSearch.isEmpty {
                            Button { modelSearch = "" } label: {
                                Image(systemName: "xmark.circle.fill").foregroundStyle(LapwingTheme.mutedText(scheme))
                            }
                            .buttonStyle(.plain)
                        }
                    }
                    .padding(.horizontal, 10)
                    .padding(.vertical, 7)
                    .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.surface(scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))

                    // Scrollable model list
                    ScrollView {
                        LazyVStack(spacing: 5) {
                            modelRow(id: "auto", isRoute: true, isSelected: selectedModel == "auto")
                            ForEach(model.routes.filter { $0.id != "auto" }) { r in
                                modelRow(id: r.id, isRoute: true, isSelected: selectedModel == r.id)
                            }
                            ForEach(filteredModels.filter { $0.id != "auto" && $0.isRoute != true }.prefix(80)) { m in
                                modelRow(id: m.id, isRoute: false, isSelected: selectedModel == m.id, provider: m.providers?.first)
                            }
                        }
                        .padding(6)
                    }
                    .frame(maxHeight: .infinity)
                    .background(RoundedRectangle(cornerRadius: 11).fill(LapwingTheme.surface(scheme).opacity(0.6)))
                    .overlay(RoundedRectangle(cornerRadius: 11).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                }
                .padding(14)

                Divider().background(LapwingTheme.borderSubtle(scheme))

                // Collapsible Parameters bar
                VStack(alignment: .leading, spacing: 10) {
                    Button {
                        withAnimation(.easeInOut(duration: 0.15)) { showParams.toggle() }
                    } label: {
                        HStack {
                            Text(model.t("playground.lbl_parameters", fallback: "Parameters"))
                                .font(.system(size: 11.5, weight: .semibold))
                                .foregroundStyle(LapwingTheme.text700(scheme))
                            Spacer()
                            Text("Temp \(String(format: "%.1f", temperature)) · Max \(maxTokens) · \(streamOutput ? "Stream" : "Sync")")
                                .font(.system(size: 11, design: .monospaced))
                                .foregroundStyle(LapwingTheme.mutedText(scheme))
                            Image(systemName: showParams ? "chevron.up" : "chevron.down")
                                .font(.system(size: 9.5, weight: .bold))
                                .foregroundStyle(LapwingTheme.mutedText(scheme))
                        }
                    }
                    .buttonStyle(.plain)

                    if showParams {
                        VStack(alignment: .leading, spacing: 8) {
                            HStack {
                                Text(model.t("playground.param_temperature", fallback: "Temperature")).font(.system(size: 11))
                                Slider(value: $temperature, in: 0...2, step: 0.1)
                                Text(String(format: "%.1f", temperature)).font(.system(size: 11, design: .monospaced)).frame(width: 28)
                            }
                            HStack(spacing: 12) {
                                HStack(spacing: 6) {
                                    Text(model.t("playground.param_max_tokens", fallback: "Max tokens")).font(.system(size: 11))
                                    TextField("4096", text: $maxTokens)
                                        .textFieldStyle(.plain)
                                        .font(.system(size: 11, design: .monospaced))
                                        .padding(.horizontal, 7).padding(.vertical, 4)
                                        .frame(width: 68)
                                        .background(RoundedRectangle(cornerRadius: 6).fill(LapwingTheme.surface(scheme)))
                                        .overlay(RoundedRectangle(cornerRadius: 6).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                                }
                                Spacer()
                                HStack(spacing: 6) {
                                    Text(model.t("playground.param_streaming", fallback: "Stream")).font(.system(size: 11))
                                    LapwingSwitch(isOn: $streamOutput, activeColor: LapwingTheme.violet, width: 30, height: 17)
                                }
                            }
                            TextField("System prompt (optional)", text: $systemPrompt)
                                .textFieldStyle(.plain)
                                .font(.system(size: 11))
                                .padding(7)
                                .background(RoundedRectangle(cornerRadius: 7).fill(LapwingTheme.surface(scheme)))
                                .overlay(RoundedRectangle(cornerRadius: 7).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                        }
                    }
                }
                .padding(.horizontal, 14)
                .padding(.vertical, 11)
            }
            .frame(width: 390)
            .frame(maxHeight: .infinity)
            .background(RoundedRectangle(cornerRadius: 16, style: .continuous).fill(LapwingTheme.panel(scheme)))
            .overlay(RoundedRectangle(cornerRadius: 16, style: .continuous).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))

            // Right Panel: Prompt + Output + Footer
            VStack(spacing: 12) {
                HStack {
                    Text(model.t("playground.shortcut_send_hint", fallback: "Press ⌘/Ctrl + Enter to send"))
                        .font(.system(size: 11.5))
                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                    Spacer()
                    Button(model.t("playground.btn_clear", fallback: "Clear")) {
                        outputText = ""
                        outputError = ""
                        outputProvider = ""
                        outputLatencyMS = nil
                        outputTokens = ""
                    }
                    .buttonStyle(SecondaryGhostButtonStyle())

                    if running {
                        Button {
                            activeTask?.cancel()
                            running = false
                        } label: {
                            Label(model.t("playground.btn_stop", fallback: "Stop"), systemImage: "stop.fill")
                        }
                        .buttonStyle(DangerButtonStyle())
                    } else {
                        Button {
                            runChatOrResponses()
                        } label: {
                            Label(model.t("playground.btn_send", fallback: "Send"), systemImage: "paperplane")
                        }
                        .buttonStyle(PrimaryVioletButtonStyle())
                        .keyboardShortcut(.return, modifiers: .command)
                        .disabled(prompt.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    }
                }

                // Prompt editor
                TextEditor(text: $prompt)
                    .font(.system(size: 13))
                    .scrollContentBackground(.hidden)
                    .padding(10)
                    .frame(height: 92)
                    .background(RoundedRectangle(cornerRadius: 11).fill(LapwingTheme.surface(scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 11).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))

                // Output card
                VStack(alignment: .leading, spacing: 10) {
                    HStack(spacing: 9) {
                        ZStack {
                            RoundedRectangle(cornerRadius: 8, style: .continuous)
                                .fill(LapwingTheme.violet)
                            Image(systemName: "sparkles")
                                .font(.system(size: 12, weight: .semibold))
                                .foregroundStyle(.white)
                        }
                        .frame(width: 26, height: 26)

                        Text(selectedModel)
                            .font(.system(size: 12.5, weight: .bold, design: .monospaced))
                            .foregroundStyle(LapwingTheme.text900(scheme))
                        Text(model.t("playground.role_assistant", fallback: "Assistant"))
                            .font(.system(size: 11.5))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))

                        Spacer()

                        if !outputText.isEmpty {
                            Button {
                                model.copyToClipboard(outputText)
                                showToast(.success, model.t("common.copied", fallback: "Copied output"))
                            } label: {
                                Label(model.t("playground.btn_copy_output", fallback: "Copy Output"), systemImage: "doc.on.doc")
                            }
                            .buttonStyle(SecondaryGhostButtonStyle())
                        }
                    }

                    ScrollView {
                        if running && outputText.isEmpty {
                            HStack(spacing: 8) {
                                ProgressView().controlSize(.small)
                                Text("Waiting for \(selectedModel) via \(mode == .responses ? "/api/playground/responses" : "/api/playground/chat")…")
                                    .font(.system(size: 12))
                                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                            }
                            .frame(maxWidth: .infinity, alignment: .leading)
                        } else if !outputError.isEmpty {
                            Text(outputError)
                                .font(.system(size: 12, design: .monospaced))
                                .foregroundStyle(LapwingTheme.rose)
                                .textSelection(.enabled)
                                .frame(maxWidth: .infinity, alignment: .leading)
                        } else if outputText.isEmpty {
                            Text(model.t("playground.empty_output", fallback: "Click Send above to run inference test"))
                                .font(.system(size: 12.5))
                                .italic()
                                .foregroundStyle(LapwingTheme.mutedText(scheme))
                                .frame(maxWidth: .infinity, alignment: .leading)
                        } else {
                            Text(outputText)
                                .font(.system(size: 13))
                                .foregroundStyle(LapwingTheme.text900(scheme))
                                .textSelection(.enabled)
                                .frame(maxWidth: .infinity, alignment: .leading)
                        }
                    }
                    .frame(maxHeight: .infinity)
                }
                .padding(14)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .background(RoundedRectangle(cornerRadius: 12).fill(LapwingTheme.surface(scheme).opacity(0.7)))
                .overlay(RoundedRectangle(cornerRadius: 12).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))

                // Footer strip
                HStack(spacing: 10) {
                    Text("\(model.t("playground.meta_provider", fallback: "Provider")):")
                        .font(.system(size: 11.5))
                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                    let provLabel = outputProvider.isEmpty
                        ? (selectedModel == "auto" ? model.t("playground.auto_routing", fallback: "Auto Routing") : selectedModel)
                        : outputProvider
                    Text(provLabel)
                        .font(.system(size: 11, weight: .semibold, design: .monospaced))
                        .foregroundStyle(LapwingTheme.violetSoft)
                        .padding(.horizontal, 8)
                        .padding(.vertical, 3)
                        .background(Capsule().fill(LapwingTheme.tint100(LapwingTheme.violet500, scheme)))
                        .lineLimit(1)

                    Spacer()

                    Text("\(model.t("playground.meta_latency", fallback: "Latency")):")
                        .font(.system(size: 11.5))
                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                    Text(LapwingTheme.formatLatency(outputLatencyMS))
                        .font(.system(size: 11.5, weight: .semibold, design: .monospaced))
                        .foregroundStyle(LapwingTheme.text900(scheme))

                    Text("\(model.t("playground.meta_tokens", fallback: "Tokens")):")
                        .font(.system(size: 11.5))
                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                    Text(outputTokens.isEmpty ? "—" : outputTokens)
                        .font(.system(size: 11.5, weight: .semibold, design: .monospaced))
                        .foregroundStyle(LapwingTheme.text900(scheme))
                }
                .padding(.top, 2)
            }
            .padding(16)
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .background(RoundedRectangle(cornerRadius: 16, style: .continuous).fill(LapwingTheme.panel(scheme)))
            .overlay(RoundedRectangle(cornerRadius: 16, style: .continuous).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
        }
        .frame(maxHeight: .infinity)
    }

    private func availSegBtn(_ filter: AvailFilter, _ title: String, dotColor: Color?) -> some View {
        let active = availFilter == filter
        return Button { availFilter = filter } label: {
            HStack(spacing: 4) {
                if let dotColor {
                    Circle().fill(dotColor).frame(width: 5.5, height: 5.5)
                }
                Text(title)
                    .font(.system(size: 10.5, weight: active ? .bold : .medium))
                    .lineLimit(1)
            }
            .foregroundStyle(active ? LapwingTheme.text900(scheme) : LapwingTheme.mutedText(scheme))
            .frame(maxWidth: .infinity)
            .padding(.vertical, 5)
            .background(RoundedRectangle(cornerRadius: 7).fill(active ? LapwingTheme.slate100(scheme) : Color.clear))
        }
        .buttonStyle(.plain)
    }

    private var wrappedProviderChips: some View {
        let list = expandProviders ? providerCounts : Array(providerCounts.prefix(5))
        return VStack(alignment: .leading, spacing: 5) {
            LazyVGrid(columns: [GridItem(.adaptive(minimum: 144), spacing: 5, alignment: .leading)], spacing: 5) {
                Button { providerChip = "all" } label: {
                    HStack(spacing: 4) {
                        Text(model.t("models.all_providers", fallback: "All Providers")).font(.system(size: 10.5, weight: .semibold)).lineLimit(1).fixedSize()
                        Text("\(model.modelsTotal > 0 ? model.modelsTotal : model.models.count)")
                            .font(.system(size: 9.5, weight: .bold, design: .monospaced))
                            .padding(.horizontal, 4).padding(.vertical, 1)
                            .background(Capsule().fill(Color.white.opacity(providerChip == "all" ? 0.2 : 0.08)))
                            .fixedSize()
                    }
                    .foregroundStyle(providerChip == "all" ? .white : LapwingTheme.text700(scheme))
                    .padding(.horizontal, 9).padding(.vertical, 4)
                    .background(Capsule().fill(providerChip == "all" ? LapwingTheme.violet : LapwingTheme.slate100(scheme)))
                }
                .buttonStyle(.plain)

                ForEach(list, id: \.name) { item in
                    let active = providerChip == item.name
                    Button { providerChip = item.name } label: {
                        HStack(spacing: 4) {
                            ProviderGlyph(name: item.name, type: item.name, size: 12)
                            Text(item.name).font(.system(size: 10.5, weight: .medium)).lineLimit(1)
                            Text("\(item.count)")
                                .font(.system(size: 9.5, design: .monospaced))
                                .foregroundStyle(active ? Color.white.opacity(0.85) : LapwingTheme.mutedText(scheme))
                        }
                        .foregroundStyle(active ? .white : LapwingTheme.text700(scheme))
                        .padding(.horizontal, 8).padding(.vertical, 4)
                        .background(Capsule().fill(active ? LapwingTheme.violet : LapwingTheme.surface(scheme)))
                        .overlay(Capsule().strokeBorder(active ? LapwingTheme.violet : LapwingTheme.border(scheme), lineWidth: 0.75))
                    }
                    .buttonStyle(.plain)
                }

                if providerCounts.count > 5 {
                    Button(expandProviders ? "Less" : "\(model.t("models.more_providers", fallback: "More")) (+\(providerCounts.count - 5))") {
                        expandProviders.toggle()
                    }
                    .buttonStyle(.plain)
                    .font(.system(size: 10.5, weight: .semibold))
                    .foregroundStyle(LapwingTheme.violetSoft)
                    .padding(.horizontal, 8).padding(.vertical, 4)
                    .background(Capsule().fill(LapwingTheme.surface(scheme)))
                    .overlay(Capsule().strokeBorder(LapwingTheme.border(scheme), lineWidth: 0.75))
                }
            }
        }
    }

    private func modelRow(id: String, isRoute: Bool, isSelected: Bool, provider: String? = nil) -> some View {
        Button { selectedModel = id } label: {
            HStack(spacing: 8) {
                if isRoute {
                    Image(systemName: "sparkles")
                        .font(.system(size: 12))
                        .foregroundStyle(LapwingTheme.violetSoft)
                        .frame(width: 18)
                } else {
                    ProviderGlyph(name: provider ?? id, type: provider, size: 18)
                }
                Text(id)
                    .font(.system(size: 12, weight: isSelected ? .bold : .medium, design: .monospaced))
                    .foregroundStyle(LapwingTheme.text900(scheme))
                    .lineLimit(1)
                Spacer()
                if isRoute {
                    Text(model.t("routes.title", fallback: "Routes"))
                        .font(.system(size: 10, weight: .semibold))
                        .foregroundStyle(LapwingTheme.violetSoft)
                        .padding(.horizontal, 6)
                        .padding(.vertical, 2)
                        .background(Capsule().fill(LapwingTheme.tint100(LapwingTheme.violet500, scheme)))
                }
                if isSelected {
                    Image(systemName: "checkmark")
                        .font(.system(size: 10.5, weight: .bold))
                        .foregroundStyle(LapwingTheme.violetSoft)
                }
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 8)
            .background(RoundedRectangle(cornerRadius: 9).fill(isSelected ? LapwingTheme.tint100(LapwingTheme.violet500, scheme) : Color.clear))
            .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(isSelected ? LapwingTheme.violet500.opacity(0.6) : LapwingTheme.borderSubtle(scheme), lineWidth: isSelected ? 1 : 0.75))
        }
        .buttonStyle(.plain)
    }

    // MARK: - Multimodal Layout (Image / Audio / Video)

    private var multimodalEndpoint: String {
        switch mode {
        case .image: return "/api/playground/images"
        case .audio:
            switch audioSub {
            case .tts: return "/api/playground/audio/speech"
            case .stt: return "/api/playground/audio/transcriptions"
            case .music: return "/api/playground/audio/music"
            }
        case .video: return "/api/playground/videos"
        default: return "/api/playground/chat"
        }
    }

    private var multimodalLayout: some View {
        HStack(alignment: .top, spacing: 16) {
            // Left params
            ScrollView {
                VStack(alignment: .leading, spacing: 12) {
                    if mode == .audio {
                        HStack(spacing: 3) {
                            ForEach(AudioSubMode.allCases) { sub in
                                let active = audioSub == sub
                                Button(localizedAudioSubTitle(sub)) { audioSub = sub }
                                    .buttonStyle(.plain)
                                    .font(.system(size: 11, weight: .semibold))
                                    .foregroundStyle(active ? .white : LapwingTheme.text700(scheme))
                                    .frame(maxWidth: .infinity)
                                    .padding(.vertical, 5)
                                    .background(RoundedRectangle(cornerRadius: 7).fill(active ? LapwingTheme.violet : Color.clear))
                            }
                        }
                        .padding(2)
                        .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.surface(scheme)))
                        .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                    }

                    labeledInput("Model ID", text: $selectedModel, placeholder: "auto")

                    if mode == .image {
                        labeledInput(model.t("multimodal.size", fallback: "Size"), text: $imgSize, placeholder: "1024x1024")
                        labeledInput(model.t("multimodal.quality", fallback: "Quality"), text: $imgQuality, placeholder: "standard / hd")
                        labeledInput(model.t("multimodal.negative_prompt", fallback: "Negative Prompt"), text: $imgNegPrompt, placeholder: "Optional")
                        labeledInput(model.t("multimodal.ref_image_url", fallback: "Reference Image URL"), text: $imgRefURL, placeholder: "Optional")
                    } else if mode == .audio && audioSub == .tts {
                        labeledInput(model.t("multimodal.voice", fallback: "Voice"), text: $ttsVoice, placeholder: "alloy")
                        labeledInput(model.t("multimodal.format", fallback: "Format"), text: $ttsFormat, placeholder: "mp3 / wav")
                        labeledInput(model.t("multimodal.speed", fallback: "Speed"), text: $ttsSpeed, placeholder: "1.0")
                        labeledInput(model.t("multimodal.instructions", fallback: "Style Instructions"), text: $ttsInstructions, placeholder: "Optional")
                    } else if mode == .audio && audioSub == .stt {
                        VStack(alignment: .leading, spacing: 6) {
                            Text("Audio File").font(.system(size: 11, weight: .semibold)).foregroundStyle(LapwingTheme.text700(scheme))
                            HStack(spacing: 6) {
                                TextField("/path/to/audio.mp3 or .wav", text: $sttFilePath)
                                    .textFieldStyle(.plain)
                                    .font(.system(size: 11.5, design: .monospaced))
                                    .padding(7)
                                    .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.surface(scheme)))
                                    .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                                Button("Choose…") {
                                    let panel = NSOpenPanel()
                                    panel.canChooseFiles = true
                                    panel.canChooseDirectories = false
                                    if panel.runModal() == .OK, let url = panel.url {
                                        sttFilePath = url.path
                                    }
                                }
                                .buttonStyle(SecondaryGhostButtonStyle())
                            }
                        }
                        labeledInput("Language", text: $sttLanguage, placeholder: "en")
                    } else if mode == .audio && audioSub == .music {
                        labeledInput("Title", text: $musicTitle, placeholder: "Optional")
                        labeledInput("Genre / Style", text: $musicStyle, placeholder: "lo-fi synth")
                        labeledInput(model.t("multimodal.duration_sec", fallback: "Duration (s)"), text: $musicDuration, placeholder: "15")
                        HStack {
                            Text(model.t("multimodal.instrumental", fallback: "Instrumental only")).font(.system(size: 11.5))
                            Spacer()
                            LapwingSwitch(isOn: $musicInstrumental, activeColor: LapwingTheme.violet, width: 32, height: 18)
                        }
                    } else if mode == .video {
                        labeledInput(model.t("multimodal.duration_sec", fallback: "Duration (s)"), text: $videoDuration, placeholder: "5")
                        labeledInput(model.t("multimodal.resolution", fallback: "Resolution"), text: $videoResolution, placeholder: "720p")
                        labeledInput(model.t("multimodal.aspect_ratio", fallback: "Aspect Ratio"), text: $videoAspect, placeholder: "16:9")
                    }

                    Divider().background(LapwingTheme.borderSubtle(scheme))

                    HStack(spacing: 6) {
                        Text("POST \(multimodalEndpoint)")
                            .font(.system(size: 10.5, weight: .semibold, design: .monospaced))
                            .foregroundStyle(LapwingTheme.violetSoft)
                            .lineLimit(1)
                        Spacer()
                        Button(model.t("multimodal.copy_curl_btn", fallback: "Copy cURL")) {
                            model.copyToClipboard(buildMultimodalCurl())
                            showToast(.success, model.t("multimodal.copied_curl_btn", fallback: "Copied cURL"))
                        }
                        .buttonStyle(SecondaryGhostButtonStyle())
                    }

                    Button(running ? model.t("multimodal.generating_status", fallback: "Generating…") : model.t("multimodal.generate_btn", fallback: "Generate")) {
                        Task { await runMultimodal() }
                    }
                    .buttonStyle(PrimaryVioletButtonStyle())
                    .frame(maxWidth: .infinity)
                    .disabled(running)
                }
                .padding(16)
            }
            .frame(width: 340)
            .background(RoundedRectangle(cornerRadius: 16).fill(LapwingTheme.panel(scheme)))
            .overlay(RoundedRectangle(cornerRadius: 16).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))

            // Right Output + Raw JSON + Recent Tasks
            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    TextEditor(text: $prompt)
                        .font(.system(size: 13))
                        .scrollContentBackground(.hidden)
                        .padding(10)
                        .frame(height: 86)
                        .background(RoundedRectangle(cornerRadius: 11).fill(LapwingTheme.surface(scheme)))
                        .overlay(RoundedRectangle(cornerRadius: 11).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))

                    LapwingCard(padding: 14, cornerRadius: 12) {
                        VStack(alignment: .leading, spacing: 10) {
                            Text(model.t("multimodal.output_title", fallback: "Output")).font(.system(size: 13, weight: .bold))
                            if let data = imgResult?.data, let first = data.first {
                                if let b64 = first.b64JSON, let imgData = Data(base64Encoded: b64), let nsImg = NSImage(data: imgData) {
                                    Image(nsImage: nsImg).resizable().scaledToFit().frame(maxHeight: 280).clipShape(RoundedRectangle(cornerRadius: 10))
                                } else if let urlStr = first.url, !urlStr.isEmpty {
                                    Text(urlStr).font(.system(size: 11.5, design: .monospaced)).textSelection(.enabled)
                                }
                            } else if !mediaStatus.isEmpty {
                                Text(mediaStatus).font(.system(size: 12)).foregroundStyle(LapwingTheme.text700(scheme)).textSelection(.enabled)
                            } else {
                                Text(model.t("multimodal.empty_output", fallback: "Submit a request to preview generated media here."))
                                    .font(.system(size: 12))
                                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                            }

                            if !mediaRawJSON.isEmpty {
                                Button(showRawJSON ? model.t("multimodal.raw_json_hide", fallback: "Hide Raw JSON") : model.t("multimodal.raw_json_show", fallback: "Show Raw JSON")) { showRawJSON.toggle() }
                                    .buttonStyle(.plain)
                                    .font(.system(size: 11, weight: .semibold))
                                    .foregroundStyle(LapwingTheme.violetSoft)
                                if showRawJSON {
                                    Text(mediaRawJSON)
                                        .font(.system(size: 10.5, design: .monospaced))
                                        .textSelection(.enabled)
                                        .padding(10)
                                        .frame(maxWidth: .infinity, alignment: .leading)
                                        .background(RoundedRectangle(cornerRadius: 8).fill(Color(hex: 0x0B0F16)))
                                        .foregroundStyle(Color(hex: 0xE2E8F0))
                                }
                            }
                        }
                    }

                    LapwingCard(padding: 14, cornerRadius: 12) {
                        VStack(alignment: .leading, spacing: 8) {
                            HStack {
                                Text("\(model.t("multimodal.recent_tasks", fallback: "Recent Tasks")) (\(model.mediaTasks.count))").font(.system(size: 13, weight: .bold))
                                Spacer()
                                Button(model.t("multimodal.refresh_task", fallback: "Refresh")) { Task { await model.fetchMediaTasks(reportError: false) } }
                                    .buttonStyle(SecondaryGhostButtonStyle())
                            }
                            if model.mediaTasks.isEmpty {
                                Text("No media tasks recorded yet.").font(.system(size: 11.5)).foregroundStyle(LapwingTheme.mutedText(scheme))
                            } else {
                                ForEach(model.mediaTasks.prefix(8)) { task in
                                    HStack(spacing: 8) {
                                        StatusPill(text: task.modality ?? "media", color: LapwingTheme.violet500)
                                        Text(task.promptSummary ?? task.model ?? task.id)
                                            .font(.system(size: 11.5))
                                            .lineLimit(1)
                                        Spacer()
                                        StatusPill(text: task.status ?? "unknown", color: task.status == "completed" ? LapwingTheme.emerald : (task.status == "failed" ? LapwingTheme.rose : LapwingTheme.amber))
                                        Button {
                                            Task { await pollTask(task.id) }
                                        } label: {
                                            Image(systemName: pollingTaskID == task.id ? "hourglass" : "arrow.clockwise")
                                                .font(.system(size: 10.5, weight: .semibold))
                                                .foregroundStyle(LapwingTheme.mutedText(scheme))
                                        }
                                        .buttonStyle(.plain)
                                        .help("Refresh task status")
                                    }
                                    .padding(.vertical, 3)
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // MARK: - MCP Debugger Layout

    private var mcpDebuggerLayout: some View {
        let presets = ["generate_image", "generate_speech", "transcribe_audio", "generate_music", "generate_video", "list_models"]
        let endpoint = model.mcpAgentStatus?.endpoint ?? "\(gatewayBaseURL)/mcp"
        return VStack(alignment: .leading, spacing: 14) {
            LapwingCard(padding: 12, cornerRadius: 12) {
                HStack(spacing: 10) {
                    StatusPill(text: "MCP Endpoint", color: LapwingTheme.violet500)
                    Text(endpoint).font(.system(size: 12, design: .monospaced)).textSelection(.enabled)
                    Spacer()
                    Button(model.t("common.copy", fallback: "Copy")) { model.copyToClipboard(endpoint); showToast(.success, model.t("common.copied", fallback: "Copied MCP URL")) }
                        .buttonStyle(SecondaryGhostButtonStyle())
                }
            }

            HStack(spacing: 6) {
                ForEach(presets, id: \.self) { t in
                    let active = mcpSelectedTool == t
                    Button(t) {
                        mcpSelectedTool = t
                        mcpArgsJSON = defaultMCPArgs(for: t)
                    }
                    .buttonStyle(.plain)
                    .font(.system(size: 11, weight: .semibold, design: .monospaced))
                    .foregroundStyle(active ? .white : LapwingTheme.text700(scheme))
                    .padding(.horizontal, 10).padding(.vertical, 5)
                    .background(Capsule().fill(active ? LapwingTheme.violet : LapwingTheme.slate100(scheme)))
                }
                Spacer()
                Button(running ? model.t("common.loading", fallback: "Calling…") : model.t("multimodal.mcp_call_btn", fallback: "Call MCP Tool")) { Task { await runMCPTool() } }
                    .buttonStyle(PrimaryVioletButtonStyle())
                    .disabled(running)
            }

            HStack(alignment: .top, spacing: 14) {
                LapwingCard(padding: 12, cornerRadius: 12) {
                    VStack(alignment: .leading, spacing: 6) {
                        Text("Arguments (JSON)").font(.system(size: 12, weight: .bold))
                        TextEditor(text: $mcpArgsJSON)
                            .font(.system(size: 11.5, design: .monospaced))
                            .scrollContentBackground(.hidden)
                            .frame(maxHeight: .infinity)
                    }
                }
                LapwingCard(padding: 12, cornerRadius: 12) {
                    VStack(alignment: .leading, spacing: 6) {
                        Text("JSON-RPC Result").font(.system(size: 12, weight: .bold))
                        ScrollView {
                            Text(mcpResultJSON.isEmpty ? model.t("multimodal.mcp_hint", fallback: "Click Call MCP Tool to inspect the live response.") : mcpResultJSON)
                                .font(.system(size: 11.5, design: .monospaced))
                                .textSelection(.enabled)
                                .frame(maxWidth: .infinity, alignment: .leading)
                        }
                    }
                }
            }
            .frame(maxHeight: .infinity)
        }
    }

    // MARK: - Models GET /v1/models Preview

    private var modelsPreviewLayout: some View {
        LapwingCard(padding: 14, cornerRadius: 14) {
            VStack(alignment: .leading, spacing: 10) {
                HStack {
                    StatusPill(text: "GET /v1/models", color: LapwingTheme.emerald)
                    TextField("Filter text…", text: $modelsPreviewFilter)
                        .textFieldStyle(.plain)
                        .font(.system(size: 12))
                        .padding(.horizontal, 9).padding(.vertical, 5)
                        .frame(width: 220)
                        .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.surface(scheme)))
                        .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                    Spacer()
                    Button(model.t("common.refresh", fallback: "Refresh")) { Task { await loadModelsJSON() } }
                        .buttonStyle(SecondaryGhostButtonStyle())
                    Button("Copy JSON") { model.copyToClipboard(modelsPreviewJSON); showToast(.success, model.t("common.copied", fallback: "Copied /v1/models JSON")) }
                        .buttonStyle(PrimaryVioletButtonStyle())
                }
                ScrollView {
                    Text(filteredModelsJSON)
                        .font(.system(size: 11, design: .monospaced))
                        .foregroundStyle(Color(hex: 0xE2E8F0))
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(14)
                        .background(RoundedRectangle(cornerRadius: 10).fill(Color(hex: 0x0B0F16)))
                }
                .frame(maxHeight: .infinity)
            }
        }
        .frame(maxHeight: .infinity)
    }

    private var filteredModelsJSON: String {
        guard !modelsPreviewFilter.isEmpty else { return modelsPreviewJSON }
        let q = modelsPreviewFilter.lowercased()
        let lines = modelsPreviewJSON.split(separator: "\n", omittingEmptySubsequences: false)
        return lines.filter { $0.lowercased().contains(q) }.joined(separator: "\n")
    }

    private func labeledInput(_ label: String, text: Binding<String>, placeholder: String) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(label).font(.system(size: 11, weight: .semibold)).foregroundStyle(LapwingTheme.text700(scheme))
            TextField(placeholder, text: text)
                .textFieldStyle(.plain)
                .font(.system(size: 12, design: .monospaced))
                .padding(8)
                .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.surface(scheme)))
                .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
        }
    }

    private func localizedModeTitle(_ m: Mode) -> String {
        switch m {
        case .chat: return model.t("multimodal.mod_chat", fallback: m.title)
        case .responses: return m.title
        case .image: return model.t("multimodal.tab_image", fallback: m.title)
        case .audio: return model.t("multimodal.tab_audio", fallback: m.title)
        case .video: return model.t("multimodal.tab_video", fallback: m.title)
        case .mcp: return "MCP"
        case .models: return model.t("nav.models", fallback: m.title)
        }
    }

    private func localizedAudioSubTitle(_ sub: AudioSubMode) -> String {
        switch sub {
        case .tts: return model.t("multimodal.sub_tts", fallback: sub.title)
        case .stt: return model.t("multimodal.sub_stt", fallback: sub.title)
        case .music: return model.t("multimodal.sub_music", fallback: sub.title)
        }
    }

    private func defaultMCPArgs(for tool: String) -> String {
        switch tool {
        case "generate_image": return "{\n  \"prompt\": \"A minimalist blue lapwing bird icon\"\n}"
        case "generate_speech": return "{\n  \"input\": \"Hello from OpenLapwing\",\n  \"voice\": \"alloy\"\n}"
        case "transcribe_audio": return "{\n  \"audio_url\": \"https://example.com/sample.mp3\"\n}"
        case "generate_music": return "{\n  \"prompt\": \"Calm lo-fi coding beat\",\n  \"duration_seconds\": 15\n}"
        case "generate_video": return "{\n  \"prompt\": \"Slow pan across snowy peaks\"\n}"
        default: return "{}"
        }
    }

    // MARK: - Execution

    private func resolveGatewayBearerKey() async -> String? {
        if let cachedGatewayKey {
            return cachedGatewayKey.isEmpty ? nil : cachedGatewayKey
        }
        let configured = (model.config?.config.apiKey ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        guard !configured.isEmpty else { return nil }
        if !configured.contains("•") {
            cachedGatewayKey = configured
            return configured
        }
        if let plain = try? await model.admin.revealProviderSecret("__gateway__") {
            let trimmed = plain.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmed.isEmpty && !trimmed.contains("•") {
                cachedGatewayKey = trimmed
                return trimmed
            }
        }
        return nil
    }

    private func shellSingleQuote(_ value: String) -> String {
        "'" + value.replacingOccurrences(of: "'", with: "'\\''") + "'"
    }

    private func buildMultimodalCurl() -> String {
        let endpointURL = gatewayBaseURL + multimodalEndpoint
        if mode == .audio && audioSub == .stt {
            let filePart = sttFilePath.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                ? "/path/to/audio.mp3"
                : sttFilePath.trimmingCharacters(in: .whitespacesAndNewlines)
            var parts = [
                "curl -X POST \(shellSingleQuote(endpointURL))",
                "-F \(shellSingleQuote("model=" + selectedModel))",
                "-F \(shellSingleQuote("file=@" + filePart))"
            ]
            let lang = sttLanguage.trimmingCharacters(in: .whitespacesAndNewlines)
            if !lang.isEmpty { parts.append("-F \(shellSingleQuote("language=" + lang))") }
            return parts.joined(separator: " ")
        }

        var payload: [String: Any] = ["model": selectedModel]
        switch mode {
        case .image:
            payload["prompt"] = prompt
            let sz = imgSize.trimmingCharacters(in: .whitespaces)
            let q = imgQuality.trimmingCharacters(in: .whitespaces)
            let neg = imgNegPrompt.trimmingCharacters(in: .whitespaces)
            let ref = imgRefURL.trimmingCharacters(in: .whitespaces)
            if !sz.isEmpty { payload["size"] = sz }
            if !q.isEmpty { payload["quality"] = q }
            if !neg.isEmpty { payload["negative_prompt"] = neg }
            if !ref.isEmpty { payload["image_url"] = ref }
        case .audio where audioSub == .tts:
            payload["input"] = prompt
            let v = ttsVoice.trimmingCharacters(in: .whitespaces)
            let f = ttsFormat.trimmingCharacters(in: .whitespaces)
            if !v.isEmpty { payload["voice"] = v }
            if !f.isEmpty { payload["response_format"] = f }
        case .audio where audioSub == .music:
            payload["prompt"] = prompt
            if let dur = Int(musicDuration), dur > 0 { payload["duration_seconds"] = dur }
        case .video:
            payload["prompt"] = prompt
            if let dur = Int(videoDuration), dur > 0 { payload["duration_seconds"] = dur }
            let res = videoResolution.trimmingCharacters(in: .whitespaces)
            let ar = videoAspect.trimmingCharacters(in: .whitespaces)
            if !res.isEmpty { payload["resolution"] = res }
            if !ar.isEmpty { payload["aspect_ratio"] = ar }
        default:
            payload["prompt"] = prompt
        }
        let jsonData = (try? JSONSerialization.data(withJSONObject: payload, options: [.sortedKeys])) ?? Data("{}".utf8)
        let jsonStr = String(data: jsonData, encoding: .utf8) ?? "{}"
        return "curl -X POST \(shellSingleQuote(endpointURL)) -H 'Content-Type: application/json' -d \(shellSingleQuote(jsonStr))"
    }

    private func parseResponsesPayload(_ data: Data) -> (text: String, usage: String, error: String?) {
        guard let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            return (String(data: data, encoding: .utf8) ?? "", "", nil)
        }
        if let errObj = obj["error"] as? [String: Any], let msg = errObj["message"] as? String, !msg.isEmpty {
            return ("", "", msg)
        }
        if let errStr = obj["error"] as? String, !errStr.isEmpty {
            return ("", "", errStr)
        }

        var usageStr = ""
        let usageObj = (obj["usage"] as? [String: Any]) ?? ((obj["response"] as? [String: Any])?["usage"] as? [String: Any])
        if let u = usageObj {
            let inTok = (u["input_tokens"] as? Int) ?? (u["prompt_tokens"] as? Int) ?? 0
            let outTok = (u["output_tokens"] as? Int) ?? (u["completion_tokens"] as? Int) ?? 0
            let totalTok = (u["total_tokens"] as? Int) ?? (inTok + outTok)
            if totalTok > 0 || inTok > 0 || outTok > 0 {
                usageStr = "\(inTok) in / \(outTok) out / \(totalTok) total"
            }
        }

        if let outText = obj["output_text"] as? String, !outText.isEmpty {
            return (outText, usageStr, nil)
        }
        if let outputArr = obj["output"] as? [[String: Any]] {
            var texts: [String] = []
            for item in outputArr {
                if let contentArr = item["content"] as? [[String: Any]] {
                    for part in contentArr {
                        if let t = part["text"] as? String, !t.isEmpty {
                            texts.append(t)
                        }
                    }
                }
            }
            if !texts.isEmpty {
                return (texts.joined(separator: "\n"), usageStr, nil)
            }
        }
        if let outputDict = obj["output"] as? [String: Any], let text = outputDict["text"] as? String, !text.isEmpty {
            return (text, usageStr, nil)
        }
        if let choices = obj["choices"] as? [[String: Any]], let msg = choices.first?["message"] as? [String: Any] {
            let reasoning = (msg["reasoning_content"] as? String) ?? ""
            let content = (msg["content"] as? String) ?? ""
            if !reasoning.isEmpty && !content.isEmpty {
                return ("\(reasoning)\n\n\(content)", usageStr, nil)
            }
            if !content.isEmpty { return (content, usageStr, nil) }
            if !reasoning.isEmpty { return (reasoning, usageStr, nil) }
        }
        if let pretty = try? JSONSerialization.data(withJSONObject: obj, options: [.prettyPrinted, .sortedKeys]),
           let str = String(data: pretty, encoding: .utf8) {
            return (str, usageStr, nil)
        }
        return (String(data: data, encoding: .utf8) ?? "", usageStr, nil)
    }

    private func runChatOrResponses() {
        let userText = prompt.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !userText.isEmpty else { return }
        running = true
        outputText = ""
        outputError = ""
        outputLatencyMS = nil
        outputTokens = ""
        let targetModel = selectedModel
        let sys = systemPrompt.trimmingCharacters(in: .whitespacesAndNewlines)
        let isResp = mode == .responses
        let temp = temperature
        let maxTokParsed = Int(maxTokens.trimmingCharacters(in: .whitespacesAndNewlines))
        let maxTokArg = (maxTokParsed ?? 0) > 0 ? maxTokParsed : nil

        activeTask = Task {
            defer { running = false }
            let start = Date()
            do {
                if isResp {
                    var payload: [String: Any] = [
                        "model": targetModel,
                        "input": userText,
                        "stream": false,
                        "temperature": temp
                    ]
                    if let maxTokArg { payload["max_tokens"] = maxTokArg }
                    if !sys.isEmpty { payload["instructions"] = sys }
                    let body = try JSONSerialization.data(withJSONObject: payload)
                    var req = URLRequest(url: model.admin.baseURL.appendingPathComponent("/api/playground/responses"))
                    req.httpMethod = "POST"
                    req.setValue("application/json", forHTTPHeaderField: "Content-Type")
                    if let key = await resolveGatewayBearerKey() {
                        req.setValue("Bearer \(key)", forHTTPHeaderField: "Authorization")
                    }
                    if let tok = model.admin.readAdminToken() { req.setValue(tok, forHTTPHeaderField: "X-Lapwing-Token") }
                    req.httpBody = body
                    let (data, response) = try await URLSession.shared.data(for: req)
                    outputLatencyMS = Int(Date().timeIntervalSince(start) * 1000)

                    if let http = response as? HTTPURLResponse {
                        let upstream = http.value(forHTTPHeaderField: "X-Gateway-Upstream")
                            ?? http.value(forHTTPHeaderField: "X-Provider")
                            ?? ""
                        let resolvedModel = http.value(forHTTPHeaderField: "X-Gateway-Model") ?? ""
                        if !upstream.isEmpty {
                            outputProvider = (!resolvedModel.isEmpty && resolvedModel != targetModel)
                                ? "\(upstream) / \(resolvedModel)"
                                : upstream
                        } else if !resolvedModel.isEmpty {
                            outputProvider = resolvedModel
                        } else {
                            outputProvider = targetModel
                        }

                        if !(200..<300).contains(http.statusCode) {
                            let parsed = parseResponsesPayload(data)
                            outputError = parsed.error ?? (String(data: data, encoding: .utf8) ?? "HTTP \(http.statusCode)")
                            return
                        }
                    } else {
                        outputProvider = targetModel
                    }

                    let parsed = parseResponsesPayload(data)
                    if let err = parsed.error {
                        outputError = err
                    } else {
                        outputText = parsed.text
                        outputTokens = parsed.usage
                    }
                } else {
                    var msgs: [[String: String]] = []
                    if !sys.isEmpty { msgs.append(["role": "system", "content": sys]) }
                    msgs.append(["role": "user", "content": userText])
                    let res = try await model.admin.playgroundChat(
                        model: targetModel,
                        messages: msgs,
                        temperature: temp,
                        maxTokens: maxTokArg
                    )
                    outputText = res.text
                    outputLatencyMS = res.latencyMS
                    outputTokens = res.usage
                    outputProvider = targetModel
                }
            } catch {
                if !Task.isCancelled { outputError = error.localizedDescription }
            }
        }
    }

    private func runMultimodal() async {
        running = true
        defer { running = false }
        mediaStatus = ""
        mediaRawJSON = ""
        imgResult = nil
        do {
            switch mode {
            case .image:
                let res = try await model.admin.generateImage(model: selectedModel, prompt: prompt, size: imgSize)
                imgResult = res
                mediaStatus = "Generated via \(res.providerUsed ?? selectedModel)"
            case .audio where audioSub == .tts:
                let data = try await model.admin.generateSpeech(model: selectedModel, input: prompt, voice: ttsVoice)
                mediaStatus = "Synthesized \(data.count) bytes (\(ttsFormat))."
            case .audio where audioSub == .music:
                let res = try await model.admin.generateMusic(model: selectedModel, prompt: prompt, durationSeconds: Int(musicDuration) ?? 15)
                mediaStatus = "Music generation submitted."
                mediaRawJSON = res.map { "\($0.key): \($0.value.stringValue)" }.joined(separator: "\n")
            case .audio:
                let path = sttFilePath.trimmingCharacters(in: .whitespacesAndNewlines)
                guard !path.isEmpty else {
                    mediaStatus = "Choose an audio file (.wav, .mp3, .m4a, .ogg, .flac) to transcribe."
                    return
                }
                let data = try await model.admin.transcribeAudio(
                    model: selectedModel,
                    fileURL: URL(fileURLWithPath: path),
                    language: sttLanguage.trimmingCharacters(in: .whitespacesAndNewlines)
                )
                let raw = String(data: data, encoding: .utf8) ?? ""
                mediaRawJSON = raw
                if let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                   let text = obj["text"] as? String {
                    mediaStatus = text
                } else {
                    mediaStatus = raw
                }
            case .video:
                let task = try await model.admin.generateVideo(model: selectedModel, prompt: prompt)
                mediaStatus = "Submitted video task \(task.id) (\(task.status ?? "queued"))"
                await model.fetchMediaTasks(reportError: false)
            default: break
            }
        } catch {
            mediaStatus = "Error: \(error.localizedDescription)"
        }
    }

    private func pollTask(_ taskID: String) async {
        pollingTaskID = taskID
        defer { pollingTaskID = nil }
        do {
            let updated = try await model.admin.mediaTask(id: taskID)
            var detail = "Task \(updated.id): \(updated.status ?? "unknown")"
            if let pct = updated.progress { detail += " (\(pct)%)" }
            if let url = updated.outputURL, !url.isEmpty { detail += "\n\(url)" }
            if let err = updated.error, !err.isEmpty { detail += "\nError: \(err)" }
            mediaStatus = detail
            await model.fetchMediaTasks(reportError: false)
        } catch {
            showToast(.error, error.localizedDescription)
        }
    }

    private func runMCPTool() async {
        running = true
        defer { running = false }
        let argsObj = (try? JSONSerialization.jsonObject(with: Data(mcpArgsJSON.utf8))) ?? [:]
        let payload: [String: Any] = [
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": ["name": mcpSelectedTool, "arguments": argsObj]
        ]
        do {
            var req = URLRequest(url: model.admin.baseURL.appendingPathComponent("/api/mcp/rpc"))
            req.httpMethod = "POST"
            req.setValue("application/json", forHTTPHeaderField: "Content-Type")
            if let tok = model.admin.readAdminToken() { req.setValue(tok, forHTTPHeaderField: "X-Lapwing-Token") }
            req.httpBody = try JSONSerialization.data(withJSONObject: payload)
            let (data, _) = try await URLSession.shared.data(for: req)
            if let obj = try? JSONSerialization.jsonObject(with: data),
               let pretty = try? JSONSerialization.data(withJSONObject: obj, options: [.prettyPrinted, .sortedKeys]) {
                mcpResultJSON = String(data: pretty, encoding: .utf8) ?? ""
            } else {
                mcpResultJSON = String(data: data, encoding: .utf8) ?? ""
            }
        } catch {
            mcpResultJSON = "Error: \(error.localizedDescription)"
        }
    }

    private func loadModelsJSON() async {
        do {
            var req = URLRequest(url: model.admin.baseURL.appendingPathComponent("/v1/models"))
            if let key = await resolveGatewayBearerKey() {
                req.setValue("Bearer \(key)", forHTTPHeaderField: "Authorization")
            }
            if let tok = model.admin.readAdminToken() { req.setValue(tok, forHTTPHeaderField: "X-Lapwing-Token") }
            let (data, _) = try await URLSession.shared.data(for: req)
            if let obj = try? JSONSerialization.jsonObject(with: data),
               let pretty = try? JSONSerialization.data(withJSONObject: obj, options: [.prettyPrinted, .sortedKeys]) {
                modelsPreviewJSON = String(data: pretty, encoding: .utf8) ?? ""
            } else {
                modelsPreviewJSON = String(data: data, encoding: .utf8) ?? ""
            }
        } catch {
            modelsPreviewJSON = "Error: \(error.localizedDescription)"
        }
    }

    private func showToast(_ kind: ToastPillView.Kind, _ text: String) {
        toast = (kind, text)
        Task {
            try? await Task.sleep(nanoseconds: 2_800_000_000)
            if toast?.text == text { toast = nil }
        }
    }
}
