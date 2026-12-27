import AppKit
import SwiftUI

struct TableColumnSpec: Identifiable, Hashable {
    let id: String
    let title: String
    let defaultWidth: CGFloat
    let minWidth: CGFloat
    let maxWidth: CGFloat
    let hideable: Bool

    init(
        id: String,
        title: String,
        defaultWidth: CGFloat,
        minWidth: CGFloat = 52,
        maxWidth: CGFloat = 760,
        hideable: Bool = true
    ) {
        self.id = id
        self.title = title
        self.defaultWidth = defaultWidth
        self.minWidth = minWidth
        self.maxWidth = maxWidth
        self.hideable = hideable
    }
}

@MainActor
final class TableColumnStore: ObservableObject {
    let tableID: String
    @Published private(set) var widths: [String: CGFloat]
    @Published private(set) var hidden: Set<String>

    private var widthsKey: String { "openlapwing.table.\(tableID).widths" }
    private var hiddenKey: String { "openlapwing.table.\(tableID).hidden" }

    init(tableID: String) {
        self.tableID = tableID
        let defaults = UserDefaults.standard
        if let saved = defaults.dictionary(forKey: "openlapwing.table.\(tableID).widths") as? [String: Double] {
            self.widths = saved.mapValues { CGFloat($0) }
        } else {
            self.widths = [:]
        }
        if let savedHidden = defaults.stringArray(forKey: "openlapwing.table.\(tableID).hidden") {
            self.hidden = Set(savedHidden)
        } else {
            self.hidden = []
        }
    }

    func width(for spec: TableColumnSpec) -> CGFloat {
        let raw = widths[spec.id] ?? spec.defaultWidth
        return min(max(raw, spec.minWidth), spec.maxWidth)
    }

    func setWidth(_ value: CGFloat, for spec: TableColumnSpec, persist: Bool = true) {
        let clamped = min(max(value.rounded(), spec.minWidth), spec.maxWidth)
        if widths[spec.id] != clamped {
            widths[spec.id] = clamped
        }
        if persist {
            saveWidths()
        }
    }

    func resetWidth(for spec: TableColumnSpec) {
        widths.removeValue(forKey: spec.id)
        saveWidths()
    }

    func isVisible(_ spec: TableColumnSpec) -> Bool {
        if !spec.hideable { return true }
        return !hidden.contains(spec.id)
    }

    func isVisible(id: String, in specs: [TableColumnSpec]) -> Bool {
        guard let spec = specs.first(where: { $0.id == id }) else { return true }
        return isVisible(spec)
    }

    func canToggle(_ spec: TableColumnSpec, in specs: [TableColumnSpec]) -> Bool {
        if !spec.hideable { return false }
        if !hidden.contains(spec.id) {
            let visibleCount = specs.filter { isVisible($0) }.count
            return visibleCount > 1
        }
        return true
    }

    func toggleVisibility(_ spec: TableColumnSpec, in specs: [TableColumnSpec]) {
        guard canToggle(spec, in: specs) else { return }
        if hidden.contains(spec.id) {
            hidden.remove(spec.id)
        } else {
            hidden.insert(spec.id)
        }
        saveHidden()
    }

    func resetAll() {
        widths = [:]
        hidden = []
        UserDefaults.standard.removeObject(forKey: widthsKey)
        UserDefaults.standard.removeObject(forKey: hiddenKey)
    }

    func totalWidth(for specs: [TableColumnSpec], spacing: CGFloat, horizontalPadding: CGFloat) -> CGFloat {
        let visible = specs.filter { isVisible($0) }
        guard !visible.isEmpty else { return horizontalPadding * 2 }
        let colsWidth = visible.reduce(CGFloat(0)) { $0 + width(for: $1) }
        return colsWidth + CGFloat(max(0, visible.count - 1)) * spacing + horizontalPadding * 2
    }

    private func saveWidths() {
        UserDefaults.standard.set(widths.mapValues { Double($0) }, forKey: widthsKey)
    }

    private func saveHidden() {
        UserDefaults.standard.set(Array(hidden).sorted(), forKey: hiddenKey)
    }
}

struct ResizableColumnHeaderCell<Label: View>: View {
    @ObservedObject var store: TableColumnStore
    let spec: TableColumnSpec
    var alignment: Alignment = .leading
    var extraWidth: CGFloat = 0
    @ViewBuilder let label: () -> Label

    @State private var dragStartWidth: CGFloat? = nil
    @State private var isHoveringHandle = false
    @Environment(\.colorScheme) private var scheme

    var body: some View {
        let colWidth = store.width(for: spec) + extraWidth
        ZStack(alignment: .trailing) {
            label()
                .frame(width: colWidth, alignment: alignment)
                .clipped()

            // Trailing drag-to-resize handle: wide invisible hit target (20pt × 30pt)
            // with a thin visual separator bar (1pt resting, 2pt while hovering/dragging).
            Rectangle()
                .fill(Color.clear)
                .frame(width: 20, height: 30)
                .overlay(alignment: .center) {
                    Rectangle()
                        .fill(
                            (isHoveringHandle || dragStartWidth != nil)
                                ? LapwingTheme.violet500.opacity(0.85)
                                : LapwingTheme.border(scheme).opacity(0.6)
                        )
                        .frame(width: (isHoveringHandle || dragStartWidth != nil) ? 2 : 1, height: 14)
                }
                .offset(x: 10)
                .contentShape(Rectangle())
                .zIndex(2)
                .onHover { hovering in
                    if hovering && !isHoveringHandle {
                        isHoveringHandle = true
                        NSCursor.resizeLeftRight.push()
                    } else if !hovering && isHoveringHandle {
                        isHoveringHandle = false
                        NSCursor.pop()
                    }
                }
                .onDisappear {
                    if isHoveringHandle {
                        isHoveringHandle = false
                        NSCursor.pop()
                    }
                }
                .gesture(
                    DragGesture(minimumDistance: 1, coordinateSpace: .global)
                        .onChanged { value in
                            let base = dragStartWidth ?? (store.width(for: spec) + extraWidth)
                            if dragStartWidth == nil {
                                dragStartWidth = base
                            }
                            store.setWidth(base + value.translation.width, for: spec, persist: false)
                        }
                        .onEnded { value in
                            let base = dragStartWidth ?? (store.width(for: spec) + extraWidth)
                            store.setWidth(base + value.translation.width, for: spec, persist: true)
                            dragStartWidth = nil
                        }
                )
                .onTapGesture(count: 2) {
                    store.resetWidth(for: spec)
                }
        }
        .frame(width: colWidth, alignment: alignment)
    }
}

extension View {
    func columnVisibilityMenu(
        store: TableColumnStore,
        columns: [TableColumnSpec],
        resetTitle: String = "Reset columns"
    ) -> some View {
        self.contextMenu {
            ForEach(columns) { col in
                Button {
                    store.toggleVisibility(col, in: columns)
                } label: {
                    if store.isVisible(col) {
                        Label(col.title, systemImage: "checkmark")
                    } else {
                        Text(col.title)
                    }
                }
                .disabled(!store.canToggle(col, in: columns))
            }
            Divider()
            Button(resetTitle) {
                store.resetAll()
            }
        }
    }
}
