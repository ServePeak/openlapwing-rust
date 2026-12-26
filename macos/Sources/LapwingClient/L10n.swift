import Foundation

/// Locale loader that reads only the active locale JSON.
/// Sources are pruned copies of `web/src/i18n/locales/<lang>.json` and
/// `cmd/desktop/locales.json` packaged under `Contents/Resources/locales`.
public final class L10n {
    public static let supportedLocales = [
        "en", "zh", "zh-TW", "ru", "fr", "pt", "es", "ja", "tr", "de", "nl", "id", "fi"
    ]

    public private(set) var locale: String
    private var strings: [String: Any] = [:]
    public let directory: URL

    public init?(locale: String? = nil, directory: URL) {
        self.directory = directory
        let chosen = locale ?? Self.resolveLocale(available: Self.availableLocales(in: directory))
        self.locale = chosen
        guard load(locale: chosen) else { return nil }
    }

    public convenience init?(locale: String? = nil, bundle: Bundle = .main) {
        let resources = bundle.resourceURL ?? bundle.bundleURL
        let directory = resources.appendingPathComponent("locales", isDirectory: true)
        self.init(locale: locale, directory: directory)
    }

    public static func availableLocales(in directory: URL) -> [String] {
        guard let names = try? FileManager.default.contentsOfDirectory(atPath: directory.path) else {
            return []
        }
        let found = Set(names.compactMap { name -> String? in
            guard name.hasSuffix(".json") else { return nil }
            let stem = String(name.dropLast(5))
            return supportedLocales.contains(stem) ? stem : nil
        })
        return supportedLocales.filter { found.contains($0) }
    }

    public static func resolveLocale(
        preferred: [String] = Locale.preferredLanguages,
        available: [String]
    ) -> String {
        let candidates = available.isEmpty ? supportedLocales : available
        for raw in preferred {
            let normalized = raw.replacingOccurrences(of: "_", with: "-")
            if candidates.contains(normalized) { return normalized }
            let lower = normalized.lowercased()
            if lower.hasPrefix("zh-hant") || lower.hasPrefix("zh-tw") {
                if candidates.contains("zh-TW") { return "zh-TW" }
            }
            let base = normalized.split(separator: "-").first.map(String.init) ?? normalized
            if let exact = candidates.first(where: { $0.lowercased() == base.lowercased() }) {
                return exact
            }
        }
        return candidates.contains("en") ? "en" : (candidates.first ?? "en")
    }

    /// Load a locale from `<directory>/<locale>.json`. Supports both flat
    /// `{key: value}` dictionaries and the desktop bundle shape
    /// `{ "en": {...}, "zh": {...} }`.
    @discardableResult
    public func load(locale: String) -> Bool {
        let url = directory.appendingPathComponent("\(locale).json")
        guard let data = try? Data(contentsOf: url),
              let root = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            if locale != "en",
               let data = try? Data(contentsOf: directory.appendingPathComponent("en.json")),
               let root = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
                self.locale = "en"
                self.strings = Self.selectLocale(root, locale: "en")
                return true
            }
            return false
        }
        self.locale = locale
        self.strings = Self.selectLocale(root, locale: locale)
        return true
    }

    private static func selectLocale(_ root: [String: Any], locale: String) -> [String: Any] {
        if let nested = root[locale] as? [String: Any] { return nested }
        let base = locale.split(separator: "-").first.map(String.init) ?? locale
        if let nested = root[base] as? [String: Any] { return nested }
        return root
    }

    /// Look up a key, supporting nested `a.b.c` keys.
    public func string(_ key: String) -> String? {
        if let direct = strings[key] as? String { return direct }
        let parts = key.split(separator: ".").map(String.init)
        var current: Any = strings
        for part in parts {
            guard let dict = current as? [String: Any], let next = dict[part] else {
                return nil
            }
            current = next
        }
        return current as? String
    }

    public func t(_ key: String, fallback: String? = nil) -> String {
        string(key) ?? fallback ?? key
    }

    public func format(_ key: String, _ arguments: CVarArg..., fallback: String? = nil) -> String {
        // Locale templates use Go-style `%s` placeholders; Swift's
        // String(format:) needs `%@` for Swift Strings.
        let template = t(key, fallback: fallback).replacingOccurrences(of: "%s", with: "%@")
        return String(format: template, arguments: arguments)
    }
}
