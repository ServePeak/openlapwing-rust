import AppKit
import LapwingClient
import SwiftUI

// MARK: - Exact design tokens mirrored from `web/src/index.css`

enum LapwingTheme {
    // Core surfaces
    static let canvasDark = Color(hex: 0x151920)
    static let panelDark = Color(hex: 0x1D222B)
    static let slate50Dark = Color(hex: 0x252B35)
    static let slate100Dark = Color(hex: 0x303744)
    static let slate200Dark = Color(hex: 0x434D5D)
    static let slate300Dark = Color(hex: 0x67768A)
    static let brandBlueDark = Color(hex: 0x529BFF)

    static let canvasLight = Color(hex: 0xF8F9FC)
    static let panelLight = Color.white
    static let slate50Light = Color(hex: 0xF8FAFC)
    static let slate100Light = Color(hex: 0xF1F5F9)
    static let slate200Light = Color(hex: 0xE2E8F0)
    static let slate300Light = Color(hex: 0xCBD5E1)
    static let brandBlueLight = Color(hex: 0x095CFA)

    // Solid accents (same in light & dark)
    static let violet = Color(hex: 0x7C3AED)       // violet-600
    static let violetHover = Color(hex: 0x6D28D9)  // violet-700
    static let violet500 = Color(hex: 0x8B5CF6)
    static let violet300 = Color(hex: 0xC4B5FD)
    static let emerald = Color(hex: 0x10B981)      // emerald-500
    static let emerald600 = Color(hex: 0x059669)
    static let emerald300 = Color(hex: 0x6EE7B7)
    static let amber = Color(hex: 0xF59E0B)        // amber-500
    static let amber600 = Color(hex: 0xD97706)
    static let amber300 = Color(hex: 0xFCD34D)
    static let rose = Color(hex: 0xF43F5E)         // rose-500
    static let rose600 = Color(hex: 0xE11D48)
    static let rose300 = Color(hex: 0xFDA4AF)
    static let sky = Color(hex: 0x0EA5E9)          // sky-500
    static let sky600 = Color(hex: 0x0284C7)
    static let sky300 = Color(hex: 0x7DD3FC)
    static let indigo = Color(hex: 0x6366F1)
    static let indigo600 = Color(hex: 0x4F46E5)
    static let indigo300 = Color(hex: 0xA5B4FC)
    static let purple = Color(hex: 0xA855F7)
    static let purple300 = Color(hex: 0xD8B4FE)
    static let pink = Color(hex: 0xEC4899)
    static let pink300 = Color(hex: 0xF9A8D4)
    static let cyan = Color(hex: 0x06B6D4)
    static let cyan300 = Color(hex: 0x67E8F9)

    static let brandBlue = Color(hex: 0x529BFF)
    static let violetSoft = Color(hex: 0xC4B5FD)

    static func canvas(_ s: ColorScheme) -> Color { s == .dark ? canvasDark : canvasLight }
    static func panel(_ s: ColorScheme) -> Color { s == .dark ? panelDark : panelLight }
    static func surface(_ s: ColorScheme) -> Color { s == .dark ? slate50Dark : slate50Light }
    static func slate100(_ s: ColorScheme) -> Color { s == .dark ? slate100Dark : slate100Light }
    static func chip(_ s: ColorScheme) -> Color { s == .dark ? slate100Dark : slate100Light }
    static func border(_ s: ColorScheme) -> Color { s == .dark ? slate200Dark.opacity(0.8) : slate200Light }
    static func borderSubtle(_ s: ColorScheme) -> Color { s == .dark ? slate100Dark : slate100Light }
    static func accentBlue(_ s: ColorScheme) -> Color { s == .dark ? brandBlueDark : brandBlueLight }

    // Labels matching CSS semantic tokens
    static func text900(_ s: ColorScheme) -> Color { s == .dark ? Color(hex: 0xFAFAFA) : Color(hex: 0x0F172A) }
    static func text700(_ s: ColorScheme) -> Color { s == .dark ? Color(hex: 0xE4E4E7) : Color(hex: 0x334155) }
    static func text500(_ s: ColorScheme) -> Color { s == .dark ? Color(hex: 0xD4D4D8) : Color(hex: 0x64748B) }
    static func text400(_ s: ColorScheme) -> Color { s == .dark ? Color(hex: 0xA1A1AA) : Color(hex: 0x616E81) }
    static func primaryText(_ s: ColorScheme) -> Color { text900(s) }
    static func mutedText(_ s: ColorScheme) -> Color { text400(s) }

    // Color-mix tinted backgrounds matching `color-mix(in srgb, hue 10%/17%/35%, panel)`
    static func tint50(_ base: Color, _ s: ColorScheme) -> Color {
        s == .dark ? base.opacity(0.12) : base.opacity(0.10)
    }
    static func tint100(_ base: Color, _ s: ColorScheme) -> Color {
        s == .dark ? base.opacity(0.20) : base.opacity(0.16)
    }
    static func tint200(_ base: Color, _ s: ColorScheme) -> Color {
        s == .dark ? base.opacity(0.35) : base.opacity(0.30)
    }

    static func activeNavBG(_ s: ColorScheme) -> Color { tint100(violet500, s) }
    static func activeNavFG(_ s: ColorScheme) -> Color { s == .dark ? violet300 : Color(hex: 0x4C1D95) }

    static func labelColor(_ base: Color, _ s: ColorScheme) -> Color {
        switch (base, s) {
        case (emerald, .dark): return emerald300
        case (amber, .dark): return amber300
        case (rose, .dark): return rose300
        case (sky, .dark): return sky300
        case (violet, .dark), (violet500, .dark): return violet300
        case (indigo, .dark): return indigo300
        case (purple, .dark): return purple300
        case (pink, .dark): return pink300
        default: return base
        }
    }

    // Formatters
    static func formatCompact(_ n: Int) -> String {
        if n >= 1_000_000 { return String(format: "%.1fM", Double(n) / 1_000_000.0) }
        if n >= 1_000 { return String(format: "%.1fK", Double(n) / 1_000.0) }
        return "\(n)"
    }

    static func formatLatency(_ ms: Int?) -> String {
        guard let ms, ms > 0 else { return "—" }
        if ms < 1 { return "<1 ms" }
        if ms >= 1000 { return String(format: "%.1f s", Double(ms) / 1000.0) }
        return "\(ms) ms"
    }

    static func formatContext(_ ctx: Int?) -> String {
        guard let ctx, ctx > 0 else { return "—" }
        if ctx >= 1_000_000 { return "\(ctx / 1_000_000)M" }
        if ctx >= 1_000 { return "\(ctx / 1_000)K" }
        return "\(ctx)"
    }

    static func formatPrice(inP: Double?, outP: Double?) -> String {
        guard let i = inP, let o = outP else { return "—" }
        if i == 0 && o == 0 { return "Free" }
        return String(format: "$%.2f / $%.2f", i, o)
    }

    static func shortTime(_ iso: String?) -> String {
        guard let iso, !iso.isEmpty else { return "—" }
        if let tIdx = iso.firstIndex(of: "T") {
            let rest = iso[iso.index(after: tIdx)...]
            return String(rest.prefix(8))
        }
        return String(iso.suffix(8))
    }

    static func shortDate(_ unix: Int64?) -> String {
        guard let unix, unix > 0 else { return "—" }
        let secs = unix > 10_000_000_000 ? TimeInterval(unix) / 1000.0 : TimeInterval(unix)
        let df = DateFormatter()
        df.dateStyle = .short
        df.timeStyle = .none
        return df.string(from: Date(timeIntervalSince1970: secs))
    }

    static func formatDuration(_ ms: Int64) -> String {
        let totalSecs = max(0, ms / 1000)
        if totalSecs < 60 { return "\(totalSecs)s" }
        let mins = totalSecs / 60
        if mins < 60 { return "\(mins)m" }
        let hrs = mins / 60
        let rem = mins % 60
        return rem > 0 ? "\(hrs)h \(rem)m" : "\(hrs)h"
    }

    static func shortenHomePath(_ path: String?) -> String {
        guard let path, !path.isEmpty else { return "" }
        let home = FileManager.default.homeDirectoryForCurrentUser.path
        if path.hasPrefix(home) {
            return "~" + path.dropFirst(home.count)
        }
        return path
    }

    static func languageTitle(_ code: String) -> String {
        switch code {
        case "en": return "English"
        case "zh": return "简体中文"
        case "zh-TW": return "繁體中文"
        case "ru": return "Русский"
        case "fr": return "Français"
        case "pt": return "Português"
        case "es": return "Español"
        case "ja": return "日本語"
        case "tr": return "Türkçe"
        case "de": return "Deutsch"
        case "nl": return "Nederlands"
        case "id": return "Bahasa Indonesia"
        case "fi": return "Suomi"
        default: return code
        }
    }

    static func loadAppIcon() -> NSImage? {
        let candidates: [URL?] = [
            Bundle.main.resourceURL?.appendingPathComponent("app_icon.png"),
            Bundle.main.bundleURL.appendingPathComponent("Contents/Resources/app_icon.png"),
            Bundle.main.bundleURL.appendingPathComponent("../Resources/app_icon.png"),
            URL(fileURLWithPath: CommandLine.arguments[0])
                .deletingLastPathComponent()
                .appendingPathComponent("../Resources/app_icon.png"),
        ]
        for url in candidates.compactMap({ $0 }) where FileManager.default.fileExists(atPath: url.path) {
            if let img = NSImage(contentsOf: url) { return img }
        }
        return nil
    }

    static func protocolDisplayName(_ raw: String?) -> String {
        switch (raw ?? "openai_compatible").lowercased() {
        case "anthropic": return "Anthropic Messages"
        case "openai_responses", "openai-responses": return "OpenAI Responses"
        case "openai_chat", "openai-chat": return "OpenAI Chat"
        case "google_ai_studio", "ai_studio", "gemini": return "AI Studio"
        case "gcp_vertex_ai", "vertex_ai", "vertex", "gcp": return "Vertex AI"
        case "fal", "fal_ai": return "fal.ai"
        case "kie", "kie_ai": return "kie.ai"
        case "replicate": return "Replicate"
        case "seeapi", "see_api": return "SeeAPI"
        default: return "OpenAI Compatible"
        }
    }
}

extension Color {
    init(hex: UInt32, opacity: Double = 1.0) {
        self.init(
            .sRGB,
            red: Double((hex >> 16) & 0xFF) / 255.0,
            green: Double((hex >> 8) & 0xFF) / 255.0,
            blue: Double(hex & 0xFF) / 255.0,
            opacity: opacity
        )
    }
}

// MARK: - Core Surfaces, Pills, Switches, Buttons

struct LapwingCard<Content: View>: View {
    @Environment(\.colorScheme) private var scheme
    var padding: CGFloat = 16
    var cornerRadius: CGFloat = 16 // rounded-2xl
    var borderColor: Color? = nil
    var fillColor: Color? = nil
    @ViewBuilder var content: () -> Content

    var body: some View {
        content()
            .padding(padding)
            .background(
                RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
                    .fill(fillColor ?? LapwingTheme.panel(scheme))
            )
            .overlay(
                RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
                    .strokeBorder(borderColor ?? LapwingTheme.border(scheme), lineWidth: 1)
            )
    }
}

struct StatusPill: View {
    @Environment(\.colorScheme) private var scheme
    let text: String
    let color: Color
    var dot: Bool = false
    var pulsing: Bool = false

    var body: some View {
        HStack(spacing: 5) {
            if dot {
                Circle()
                    .fill(color)
                    .frame(width: 6, height: 6)
                    .opacity(pulsing ? 0.9 : 1)
            }
            Text(text)
                .font(.system(size: 10.5, weight: .semibold))
                .lineLimit(1)
                .fixedSize()
        }
        .foregroundStyle(LapwingTheme.labelColor(color, scheme))
        .padding(.horizontal, 8)
        .padding(.vertical, 3)
        .background(Capsule().fill(LapwingTheme.tint50(color, scheme)))
        .overlay(Capsule().strokeBorder(LapwingTheme.tint200(color, scheme), lineWidth: 0.75))
        .fixedSize()
    }
}

/// Custom pill toggle matching Go's Tailwind switch (`w-8 h-[18px] rounded-full`,
/// emerald/violet/sky when active, slate-200 when off) — NOT macOS Aqua blue!
struct LapwingSwitch: View {
    @Environment(\.colorScheme) private var scheme
    @Binding var isOn: Bool
    var activeColor: Color = LapwingTheme.emerald
    var disabled: Bool = false
    var width: CGFloat = 34
    var height: CGFloat = 19

    var body: some View {
        Button {
            guard !disabled else { return }
            withAnimation(.spring(response: 0.22, dampingFraction: 0.8)) {
                isOn.toggle()
            }
        } label: {
            ZStack(alignment: isOn ? .trailing : .leading) {
                Capsule()
                    .fill(isOn ? activeColor : (scheme == .dark ? LapwingTheme.slate200Dark : Color(hex: 0xCBD5E1)))
                    .frame(width: width, height: height)
                Circle()
                    .fill(Color.white)
                    .frame(width: height - 4, height: height - 4)
                    .shadow(color: .black.opacity(0.18), radius: 1.5, x: 0, y: 1)
                    .padding(2)
            }
            .opacity(disabled ? 0.45 : 1.0)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(.isToggle)
        .accessibilityValue(isOn ? "On" : "Off")
    }
}

struct PrimaryVioletButtonStyle: ButtonStyle {
    var color: Color = LapwingTheme.violet
    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.system(size: 12, weight: .semibold))
            .foregroundStyle(.white)
            .padding(.horizontal, 14)
            .padding(.vertical, 7)
            .background(
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .fill(configuration.isPressed ? color.opacity(0.84) : color)
            )
    }
}

struct SecondaryGhostButtonStyle: ButtonStyle {
    @Environment(\.colorScheme) private var scheme
    var tint: Color? = nil
    func makeBody(configuration: Configuration) -> some View {
        let fg = tint.map { LapwingTheme.labelColor($0, scheme) } ?? LapwingTheme.text700(scheme)
        let bg = tint.map { LapwingTheme.tint50($0, scheme) } ?? LapwingTheme.panel(scheme)
        let bd = tint.map { LapwingTheme.tint200($0, scheme) } ?? LapwingTheme.border(scheme)
        return configuration.label
            .font(.system(size: 12, weight: .medium))
            .foregroundStyle(fg)
            .padding(.horizontal, 11)
            .padding(.vertical, 6)
            .background(
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .fill(configuration.isPressed ? LapwingTheme.slate100(scheme) : bg)
            )
            .overlay(
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .strokeBorder(bd, lineWidth: 1)
            )
    }
}

struct DangerButtonStyle: ButtonStyle {
    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.system(size: 12, weight: .semibold))
            .foregroundStyle(.white)
            .padding(.horizontal, 14)
            .padding(.vertical, 7)
            .background(
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .fill(configuration.isPressed ? LapwingTheme.rose600.opacity(0.84) : LapwingTheme.rose600)
            )
    }
}

struct LapwingCheckbox: View {
    @Environment(\.colorScheme) private var scheme
    @Binding var checked: Bool
    var indeterminate: Bool = false
    var size: CGFloat = 15

    var body: some View {
        Button {
            checked.toggle()
        } label: {
            ZStack {
                RoundedRectangle(cornerRadius: 4, style: .continuous)
                    .fill((checked || indeterminate) ? LapwingTheme.violet : LapwingTheme.panel(scheme))
                RoundedRectangle(cornerRadius: 4, style: .continuous)
                    .strokeBorder((checked || indeterminate) ? LapwingTheme.violet : LapwingTheme.border(scheme), lineWidth: 1.25)
                if indeterminate {
                    Rectangle().fill(Color.white).frame(width: size * 0.55, height: 2)
                } else if checked {
                    Image(systemName: "checkmark")
                        .font(.system(size: size * 0.62, weight: .bold))
                        .foregroundStyle(.white)
                }
            }
            .frame(width: size, height: size)
        }
        .buttonStyle(.plain)
    }
}

// MARK: - Branded Provider & Agent Glyphs (matching `ProviderIcons.tsx`)

struct ProviderGlyph: View {
    let name: String
    let type: String?
    var size: CGFloat = 22

    private var spec: (bg: Color, fg: Color, symbol: String?, text: String?) {
        let s = "\(name) \(type ?? "")".lowercased()
        if s.contains("anthropic") || s.contains("claude") {
            return (Color(hex: 0xD97757).opacity(0.14), Color(hex: 0xD97757), "sun.max.fill", nil)
        }
        if s.contains("deepseek") {
            return (Color(hex: 0x4D6BFE).opacity(0.16), Color(hex: 0x4D6BFE), nil, "DS")
        }
        if s.contains("vertex") || s.contains("gcp") {
            return (Color(hex: 0x4285F4).opacity(0.16), Color(hex: 0x4285F4), "hexagon.fill", nil)
        }
        if s.contains("gemini") || s.contains("ai_studio") || s.contains("aistudio") {
            return (Color(hex: 0x5B7BF5).opacity(0.16), Color(hex: 0x9C44F7), "sparkle", nil)
        }
        if s.contains("openrouter") {
            return (Color(hex: 0x6366F1).opacity(0.16), Color(hex: 0x6366F1), "arrow.triangle.2.circlepath", nil)
        }
        if s.contains("nvidia") {
            return (Color(hex: 0x76B900).opacity(0.16), Color(hex: 0x76B900), "eye.fill", nil)
        }
        if s.contains("cloudflare") {
            return (Color(hex: 0xF38020).opacity(0.16), Color(hex: 0xF38020), "cloud.fill", nil)
        }
        if s.contains("groq") {
            return (Color(hex: 0xF55036).opacity(0.16), Color(hex: 0xF55036), nil, "G")
        }
        if s.contains("mistral") {
            return (Color(hex: 0xFF8205).opacity(0.16), Color(hex: 0xFF8205), nil, "M")
        }
        if s.contains("opencode") {
            return (Color(hex: 0x0F172A), Color.white, "square.inset.filled", nil)
        }
        if s.contains("fal") {
            return (Color(hex: 0x18181B), Color(hex: 0xFAFAFA), nil, "F")
        }
        if s.contains("kie") {
            return (Color(hex: 0x4F46E5), Color.white, nil, "K")
        }
        if s.contains("replicate") {
            return (Color(hex: 0x111827), Color.white, nil, "R")
        }
        if s.contains("seeapi") {
            return (Color(hex: 0x0EA5E9), Color.white, "eye.fill", nil)
        }
        if s.contains("codex") {
            return (Color(hex: 0x0F172A), Color.white, "chevron.left.forwardslash.chevron.right", nil)
        }
        if s.contains("agy") || s.contains("antigravity") {
            return (Color(hex: 0x0F172A), Color(hex: 0x38BDF8), "triangle.fill", nil)
        }
        if s.contains("openclaw") {
            return (Color(hex: 0xFF5A36).opacity(0.15), Color(hex: 0xE54826), "flame.fill", nil)
        }
        if s.contains("hermes") {
            return (Color(hex: 0x0F172A), Color(hex: 0xF59E0B), "bolt.fill", nil)
        }
        if s == "pi" || s.hasPrefix("pi ") {
            return (Color(hex: 0x0F172A), Color(hex: 0x818CF8), nil, "π")
        }
        if s.contains("openai") || s.contains("responses") {
            return (Color(hex: 0x303744), Color.white, "server.rack", nil)
        }
        return (Color(hex: 0x8B5CF6).opacity(0.18), Color(hex: 0xC4B5FD), "circle.fill", nil)
    }

    var body: some View {
        ZStack {
            RoundedRectangle(cornerRadius: size * 0.28, style: .continuous)
                .fill(spec.bg)
            if let sym = spec.symbol {
                Image(systemName: sym)
                    .font(.system(size: size * 0.48, weight: .semibold))
                    .foregroundStyle(spec.fg)
            } else if let txt = spec.text {
                Text(txt)
                    .font(.system(size: txt.count > 1 ? size * 0.36 : size * 0.48, weight: .bold))
                    .foregroundStyle(spec.fg)
            }
        }
        .frame(width: size, height: size)
    }
}

// MARK: - Slide-Over Drawer & Centered Modals (matching `ModalSurface.tsx` & `ConfirmModal.tsx`)

struct SlideOverDrawer<Content: View>: View {
    @Environment(\.colorScheme) private var scheme
    var width: CGFloat = 672 // max-w-2xl
    var onClose: () -> Void
    @ViewBuilder var content: () -> Content

    var body: some View {
        ZStack(alignment: .trailing) {
            Color.black.opacity(scheme == .dark ? 0.60 : 0.40)
                .ignoresSafeArea()
                .onTapGesture { onClose() }
            content()
                .frame(width: width)
                .frame(maxHeight: .infinity)
                .background(LapwingTheme.panel(scheme))
                .overlay(alignment: .leading) {
                    Rectangle().fill(LapwingTheme.border(scheme)).frame(width: 1)
                }
                .shadow(color: .black.opacity(0.35), radius: 28, x: -6, y: 0)
                .transition(.move(edge: .trailing))
        }
        .onExitCommand { onClose() }
    }
}

struct CenteredModal<Content: View>: View {
    @Environment(\.colorScheme) private var scheme
    var width: CGFloat = 460
    var onClose: () -> Void
    @ViewBuilder var content: () -> Content

    var body: some View {
        ZStack {
            Color.black.opacity(scheme == .dark ? 0.60 : 0.40)
                .ignoresSafeArea()
                .onTapGesture { onClose() }
            content()
                .frame(width: width)
                .background(
                    RoundedRectangle(cornerRadius: 16, style: .continuous)
                        .fill(LapwingTheme.panel(scheme))
                )
                .overlay(
                    RoundedRectangle(cornerRadius: 16, style: .continuous)
                        .strokeBorder(LapwingTheme.border(scheme), lineWidth: 1)
                )
                .shadow(color: .black.opacity(0.38), radius: 30, x: 0, y: 12)
        }
        .onExitCommand { onClose() }
    }
}

struct ConfirmDialogView: View {
    @Environment(\.colorScheme) private var scheme
    enum Variant { case primary, warning, danger }
    let title: String
    var subtitle: String? = nil
    let description: String
    var icon: String = "exclamationmark.triangle.fill"
    var confirmLabel: String = "Confirm"
    var cancelLabel: String = "Cancel"
    var hideCancel: Bool = false
    var variant: Variant = .danger
    var loading: Bool = false
    let onConfirm: () -> Void
    let onCancel: () -> Void

    private var accentColor: Color {
        switch variant {
        case .danger: return LapwingTheme.rose600
        case .warning: return LapwingTheme.amber600
        case .primary: return LapwingTheme.violet
        }
    }

    var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: 10) {
                Image(systemName: icon)
                    .font(.system(size: 16))
                    .foregroundStyle(accentColor)
                VStack(alignment: .leading, spacing: 2) {
                    Text(title).font(.system(size: 14, weight: .bold))
                    if let subtitle {
                        Text(subtitle).font(.system(size: 11)).foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                }
                Spacer()
                Button { onCancel() } label: {
                    Image(systemName: "xmark")
                        .font(.system(size: 12, weight: .semibold))
                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                        .padding(6)
                }
                .buttonStyle(.plain)
            }
            .padding(.horizontal, 22)
            .padding(.vertical, 16)
            Divider().background(LapwingTheme.borderSubtle(scheme))

            Text(description)
                .font(.system(size: 12.5))
                .foregroundStyle(LapwingTheme.text700(scheme))
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.horizontal, 22)
                .padding(.vertical, 18)

            Divider().background(LapwingTheme.borderSubtle(scheme))
            HStack(spacing: 10) {
                Spacer()
                if !hideCancel {
                    Button(cancelLabel) { onCancel() }
                        .buttonStyle(SecondaryGhostButtonStyle())
                }
                Button(loading ? "Working…" : confirmLabel) { onConfirm() }
                    .buttonStyle(PrimaryVioletButtonStyle(color: accentColor))
                    .disabled(loading)
            }
            .padding(.horizontal, 22)
            .padding(.vertical, 13)
            .background(LapwingTheme.surface(scheme).opacity(0.6))
        }
    }
}

struct ToastPillView: View {
    @Environment(\.colorScheme) private var scheme
    enum Kind { case success, info, error }
    let kind: Kind
    let text: String
    let onDismiss: () -> Void

    private var color: Color {
        switch kind {
        case .success: return LapwingTheme.emerald
        case .info: return LapwingTheme.amber
        case .error: return LapwingTheme.rose
        }
    }

    private var icon: String {
        switch kind {
        case .success: return "checkmark"
        case .info: return "info.circle.fill"
        case .error: return "exclamationmark.circle.fill"
        }
    }

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: icon)
                .font(.system(size: 12, weight: .bold))
                .foregroundStyle(LapwingTheme.labelColor(color, scheme))
            Text(text)
                .font(.system(size: 12, weight: .semibold))
                .foregroundStyle(LapwingTheme.labelColor(color, scheme))
                .lineLimit(2)
            Button { onDismiss() } label: {
                Image(systemName: "xmark")
                    .font(.system(size: 9, weight: .bold))
                    .foregroundStyle(LapwingTheme.mutedText(scheme))
            }
            .buttonStyle(.plain)
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 9)
        .background(
            RoundedRectangle(cornerRadius: 12, style: .continuous)
                .fill(LapwingTheme.panel(scheme).opacity(0.96))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 12, style: .continuous)
                .strokeBorder(LapwingTheme.tint200(color, scheme), lineWidth: 1)
        )
        .shadow(color: .black.opacity(0.25), radius: 14, x: 0, y: 6)
    }
}
