#include "look.h"

#include <QContextMenuEvent>
#include <QMenu>
#include <QMouseEvent>
#include <QtMath>
#include <algorithm>
#include <QAction>
#include <QApplication>
#include <QHoverEvent>
#include <QPainter>
#include <QPainterPath>
#include <QPixmapCache>
#include <QScrollBar>
#include <QStyleHints>
#include <QStyleOptionToolButton>

namespace tern::look {

QColor mix(const QColor &a, const QColor &b, qreal t)
{
    const auto part = [t](float x, float y) { return static_cast<float>(x + (y - x) * t); };
    return QColor::fromRgbF(part(a.redF(), b.redF()), part(a.greenF(), b.greenF()), part(a.blueF(), b.blueF()));
}

bool isDark(const QPalette &palette) { return palette.color(QPalette::Base).lightness() < 128; }

QColor faint(const QPalette &palette)
{
    // Not PlaceholderText: some color schemes make it too weak to read.
    return mix(palette.color(QPalette::Base), palette.color(QPalette::Text), 0.64);
}

QColor line(const QPalette &palette)
{
    return mix(palette.color(QPalette::Window), palette.color(QPalette::WindowText), 0.14);
}

QColor flagged(const QPalette &palette) { return isDark(palette) ? QColor(0xf0, 0x7a, 0x72) : QColor(0xc0, 0x39, 0x2b); }

void paintRow(QPainter *painter, const QRect &rect, const QPalette &palette, const QColor &background, bool selected,
              bool hovered, bool focused)
{
    if (!selected && !hovered && !focused)
        return;
    const QColor accent = palette.color(QPalette::Active, QPalette::Highlight);
    const qreal strength = isDark(palette) ? 0.34 : 0.2;
    painter->save();
    painter->setRenderHint(QPainter::Antialiasing);
    painter->setPen(focused ? QPen(mix(background, accent, 0.6), 1) : QPen(Qt::NoPen));
    painter->setBrush(selected  ? QBrush(mix(background, accent, hovered ? strength + 0.05 : strength))
                      : hovered ? QBrush(mix(background, palette.color(QPalette::Text), 0.06))
                                : QBrush(Qt::NoBrush));
    painter->drawRoundedRect(QRectF(rect).adjusted(0.5, 0.5, -0.5, -0.5), Radius, Radius);
    painter->restore();
}

QPixmap avatar(const QString &name, const QString &email, int size, qreal dpr)
{
    QString initials;
    for (const QString &word : name.split(u' ', Qt::SkipEmptyParts)) {
        const QChar c = word.front();
        if (c.isLetterOrNumber())
            initials += c.toUpper();
        if (initials.size() == 2)
            break;
    }
    if (initials.isEmpty() && !email.isEmpty())
        initials = email.front().toUpper();
    // A few steps of hue are enough, and keep the cache small.
    const int hue = static_cast<int>(qHash((name.isEmpty() ? email : name).toLower()) % 24) * 15;
    const QString key = QStringLiteral("tern-avatar/%1/%2/%3/%4").arg(initials).arg(hue).arg(size).arg(dpr);
    QPixmap pm;
    if (QPixmapCache::find(key, &pm))
        return pm;
    pm = QPixmap(QSize(size, size) * dpr);
    pm.setDevicePixelRatio(dpr);
    pm.fill(Qt::transparent);
    QPainter p(&pm);
    p.setRenderHint(QPainter::Antialiasing);
    p.setPen(Qt::NoPen);
    p.setBrush(QColor::fromHsv(hue, 120, 165));
    p.drawEllipse(QRectF(0, 0, size, size));
    QFont f = QApplication::font();
    f.setWeight(QFont::DemiBold);
    f.setPixelSize(size * 2 / 5);
    p.setFont(f);
    p.setPen(Qt::white);
    p.drawText(QRectF(0, 0, size, size), Qt::AlignCenter, initials);
    p.end();
    QPixmapCache::insert(key, pm);
    return pm;
}

void installIcons()
{
    QIcon::setThemeSearchPaths(QIcon::themeSearchPaths() << QStringLiteral(":/icon-themes"));
    const auto choose = [] {
        const QPalette pal = QApplication::palette();
        const QString name = pal.color(QPalette::Window).lightness() < 128 ? QStringLiteral("tern-dark")
                                                                         : QStringLiteral("tern");
        if (QIcon::fallbackThemeName() != name)
            QIcon::setFallbackThemeName(name);
    };
    choose();
    QObject::connect(QGuiApplication::styleHints(), &QStyleHints::colorSchemeChanged, qApp, choose,
                     Qt::QueuedConnection);
}

QColor ink(const QPalette &palette, Ink ink)
{
    const bool dark = palette.color(QPalette::Base).lightness() < 128;
    switch (ink) {
    case Ink::Blue:
        return dark ? QColor(0x7c, 0xb7, 0xff) : QColor(0x1d, 0x5f, 0xa8);
    case Ink::Orange:
        return dark ? QColor(0xff, 0xb8, 0x6c) : QColor(0xb3, 0x59, 0x00);
    case Ink::Green:
        return dark ? QColor(0x8f, 0xd1, 0x8f) : QColor(0x2e, 0x7d, 0x32);
    case Ink::Purple:
        return dark ? QColor(0xd7, 0xa6, 0xff) : QColor(0x7b, 0x3f, 0xa0);
    }
    return palette.color(QPalette::Text);
}

// ------------------------------------------------------------------- rows

void contentOption(QStyleOptionViewItem *option)
{
    option->state &= ~(QStyle::State_Selected | QStyle::State_MouseOver | QStyle::State_HasFocus);
    if (option->widget)
        option->palette = option->widget->palette();
}

RowView::RowView(QWidget *parent) : QTreeView(parent)
{
    // No frames around the panes: Breeze draws a frame line on each side of
    // the scrollbar between them. The splitter alone separates the panes.
    setFrameShape(QFrame::NoFrame);
    setMouseTracking(true);
    viewport()->setAttribute(Qt::WA_Hover);
}

void RowView::setEmptyText(const QString &text)
{
    if (text == m_emptyText)
        return;
    m_emptyText = text;
    viewport()->update();
}

void RowView::drawRow(QPainter *painter, const QStyleOptionViewItem &option, const QModelIndex &index) const
{
    const QModelIndex first = index.siblingAtColumn(0);
    // Date sections and the like can't be selected: plain text.
    if (index.flags() & Qt::ItemIsSelectable) {
        const bool focused = hasFocus() && currentIndex().siblingAtColumn(0) == first
                             && selectionMode() == QAbstractItemView::ExtendedSelection;
        const QRect row(4, option.rect.top() + 1, viewport()->width() - 8, option.rect.height() - 2);
        paintRow(painter, row, palette(), palette().color(viewport()->backgroundRole()),
                 selectionModel()->isSelected(first), m_hovered == first, focused);
    }
    // The base class also asks the style for a selected background.
    QStyleOptionViewItem opt(option);
    opt.palette.setColor(QPalette::Highlight, Qt::transparent);
    QTreeView::drawRow(painter, opt, index);
}

void RowView::drawBranches(QPainter *painter, const QRect &rect, const QModelIndex &index) const
{
    if (!model()->hasChildren(index))
        return;
    // The last step of the indentation belongs to this row.
    const int step = indentation();
    const bool rtl = isRightToLeft();
    const QRectF cell(rtl ? rect.left() : rect.right() - step + 1, rect.top(), step, rect.height());
    painter->save();
    painter->setRenderHint(QPainter::Antialiasing);
    painter->setPen(QPen(faint(palette()), 1.4, Qt::SolidLine, Qt::RoundCap, Qt::RoundJoin));
    painter->translate(cell.center());
    if (!isExpanded(index))
        painter->rotate(rtl ? 90 : -90);
    painter->drawPolyline(QPolygonF{QPointF(-3.5, -1.75), QPointF(0, 1.75), QPointF(3.5, -1.75)});
    painter->restore();
}

void RowView::paintEvent(QPaintEvent *event)
{
    QTreeView::paintEvent(event);
    if (m_emptyText.isEmpty() || !model() || model()->rowCount() > 0)
        return;
    QPainter p(viewport());
    p.setPen(faint(palette()));
    p.drawText(viewport()->rect().adjusted(16, 16, -16, -16), Qt::AlignCenter | Qt::TextWordWrap, m_emptyText);
}

void RowView::scrollTo(const QModelIndex &index, ScrollHint hint)
{
    const int x = horizontalScrollBar()->value();
    QTreeView::scrollTo(index, hint);
    horizontalScrollBar()->setValue(x);
}

void RowView::focusInEvent(QFocusEvent *event)
{
    // The base class would make the first row the current one, for example
    // when a menu closes: that opens a message and marks it read.
    if (currentIndex().isValid())
        QTreeView::focusInEvent(event);
    else
        QWidget::focusInEvent(event);
}

bool RowView::viewportEvent(QEvent *event)
{
    switch (event->type()) {
    case QEvent::HoverEnter:
    case QEvent::HoverMove:
        setHovered(indexAt(static_cast<QHoverEvent *>(event)->position().toPoint()));
        break;
    case QEvent::HoverLeave:
    case QEvent::Leave:
        setHovered({});
        break;
    default:
        break;
    }
    return QTreeView::viewportEvent(event);
}

void RowView::setHovered(const QModelIndex &index)
{
    const QModelIndex first = index.siblingAtColumn(0);
    if (m_hovered == first)
        return;
    updateRow(m_hovered);
    m_hovered = first;
    updateRow(m_hovered);
}

void RowView::updateRow(const QModelIndex &index)
{
    if (!index.isValid())
        return;
    const QRect r = visualRect(index);
    viewport()->update(0, r.top(), viewport()->width(), r.height());
}

// ----------------------------------------------------------------- header

ColumnHeader::ColumnHeader(QWidget *parent) : QHeaderView(Qt::Horizontal, parent)
{
    setHighlightSections(false);
    viewport()->setBackgroundRole(QPalette::Base);
}

QSize ColumnHeader::sizeHint() const { return {QHeaderView::sizeHint().width(), fontMetrics().height() + 12}; }

void ColumnHeader::paintEvent(QPaintEvent *event)
{
    QPainter p(viewport());
    p.fillRect(event->rect(), palette().color(QPalette::Base));
    p.fillRect(0, viewport()->height() - 1, viewport()->width(), 1, line(palette()));
    p.end();
    QHeaderView::paintEvent(event);
    // Where to grab, only while the mouse is here: the list has no lines.
    if (!m_hovered && !m_drag)
        return;
    QPainter over(viewport());
    for (const Grip &g : grips())
        over.fillRect(g.x, 6, 1, viewport()->height() - 13, line(palette()));
}

void ColumnHeader::setColumns(const QList<Column> &columns, int fill)
{
    m_drag.reset();
    m_columns = columns;
    m_fill = fill;
    if (columns.isEmpty())
        return;
    setMinimumSectionSize(16);
    // Not Interactive: QHeaderView would move the borders its own way.
    setSectionResizeMode(QHeaderView::Fixed);
    layOut();
}

int ColumnHeader::minimumWidth(int section) const { return section == m_fill ? 120 : 48; }

QList<ColumnHeader::Grip> ColumnHeader::grips() const
{
    QList<Grip> grips;
    if (m_columns.size() != count())
        return grips;
    const int n = count();
    for (int i = 0; i + 1 < n; ++i) {
        Grip g;
        for (int j = i; j >= 0 && g.before < 0; --j)
            if (!m_columns[j].fixed)
                g.before = j;
        for (int j = i + 1; j < n && g.after < 0; ++j)
            if (!m_columns[j].fixed)
                g.after = j;
        if (g.before < 0 || g.after < 0)
            continue;
        g.x = sectionViewportPosition(i) + (isRightToLeft() ? 0 : sectionSize(i)) - 1;
        grips << g;
    }
    return grips;
}

void ColumnHeader::apply(const QList<int> &widths)
{
    // Shrink first, so that the sum never needs a scroll bar.
    for (const bool grow : {false, true})
        for (int i = 0; i < widths.size(); ++i)
            if (grow == (widths[i] > sectionSize(i)))
                resizeSection(i, widths[i]);
}

void ColumnHeader::layOut()
{
    const int width = viewport()->width();
    if (m_columns.isEmpty() || m_columns.size() != count() || width <= 0)
        return;
    QList<int> widths;
    int others = 0;
    int spare = 0; // what the others can give in a narrow window
    for (int i = 0; i < m_columns.size(); ++i) {
        widths << (i == m_fill ? 0 : m_columns[i].width);
        others += widths[i];
        if (i != m_fill && !m_columns[i].fixed)
            spare += qMax(0, widths[i] - minimumWidth(i));
    }
    const int missing = qBound(0, others + minimumWidth(m_fill) - width, spare);
    if (missing > 0) {
        for (int i = 0; i < m_columns.size(); ++i) {
            if (i == m_fill || m_columns[i].fixed)
                continue;
            const int take = qCeil(qreal(missing) * qMax(0, widths[i] - minimumWidth(i)) / spare);
            widths[i] -= take;
            others -= take;
        }
    }
    widths[m_fill] = qMax(minimumWidth(m_fill), width - others);
    apply(widths);
}

void ColumnHeader::drag(int x)
{
    int distance = isRightToLeft() ? m_dragX - x : x - m_dragX;
    // The nearest column gives first, then the ones behind it.
    const int step = distance > 0 ? 1 : -1;
    const int from = distance > 0 ? m_drag->after : m_drag->before;
    const int to = distance > 0 ? m_drag->before : m_drag->after;
    distance = qAbs(distance);
    QList<int> widths = m_dragWidths;
    for (int i = from; i >= 0 && i < widths.size() && distance > 0; i += step) {
        if (m_columns[i].fixed)
            continue;
        const int take = qBound(0, widths[i] - minimumWidth(i), distance);
        widths[i] -= take;
        widths[to] += take;
        distance -= take;
    }
    apply(widths);
}

void ColumnHeader::resizeEvent(QResizeEvent *event)
{
    QHeaderView::resizeEvent(event);
    if (!m_drag)
        layOut();
}

bool ColumnHeader::viewportEvent(QEvent *event)
{
    if (event->type() == QEvent::Enter || event->type() == QEvent::Leave) {
        m_hovered = event->type() == QEvent::Enter;
        viewport()->update();
    }
    return QHeaderView::viewportEvent(event);
}

static constexpr int GripReach = 5;

void ColumnHeader::mousePressEvent(QMouseEvent *event)
{
    if (event->button() == Qt::LeftButton) {
        const int x = event->position().toPoint().x();
        for (const Grip &g : grips()) {
            if (qAbs(g.x - x) > GripReach)
                continue;
            m_drag = g;
            m_dragX = x;
            m_dragWidths.clear();
            for (int i = 0; i < count(); ++i)
                m_dragWidths << sectionSize(i);
            return;
        }
    }
    QHeaderView::mousePressEvent(event);
}

void ColumnHeader::mouseMoveEvent(QMouseEvent *event)
{
    const int x = event->position().toPoint().x();
    if (m_drag) {
        drag(x);
        return;
    }
    const QList<Grip> all = grips();
    const bool near = std::any_of(all.begin(), all.end(), [x](const Grip &g) { return qAbs(g.x - x) <= GripReach; });
    if (near)
        viewport()->setCursor(Qt::SplitHCursor);
    else
        viewport()->unsetCursor();
    QHeaderView::mouseMoveEvent(event);
}

void ColumnHeader::mouseReleaseEvent(QMouseEvent *event)
{
    if (!m_drag) {
        QHeaderView::mouseReleaseEvent(event);
        return;
    }
    if (event->button() != Qt::LeftButton)
        return;
    m_drag.reset();
    bool changed = false;
    for (int i = 0; i < m_columns.size(); ++i)
        changed |= sectionSize(i) != m_dragWidths[i];
    if (changed) {
        // All of them: a narrow window may show less than was asked for.
        for (int i = 0; i < m_columns.size(); ++i)
            if (i != m_fill && !m_columns[i].fixed)
                m_columns[i].width = sectionSize(i);
        Q_EMIT widthsChanged();
    }
    layOut();
    viewport()->update();
}

void ColumnHeader::contextMenuEvent(QContextMenuEvent *event)
{
    QMenu menu(this);
    QAction *reset = menu.addAction(tr("Reset Column Widths"));
    if (menu.exec(event->globalPos()) != reset)
        return;
    for (Column &c : m_columns)
        c.width = c.standardWidth;
    layOut();
    Q_EMIT widthsChanged();
}

void ColumnHeader::paintSection(QPainter *painter, const QRect &rect, int section) const
{
    const QString text = model()->headerData(section, orientation(), Qt::DisplayRole).toString();
    const QIcon icon = model()->headerData(section, orientation(), Qt::DecorationRole).value<QIcon>();
    painter->save();
    painter->setRenderHint(QPainter::Antialiasing);
    painter->fillRect(rect.adjusted(0, 0, 0, -1), palette().color(QPalette::Base));
    if (text.isEmpty() && !icon.isNull())
        icon.paint(painter, QRect(rect.center() - QPoint(7, 8), QSize(16, 16)), Qt::AlignCenter, QIcon::Disabled);
    QFont f = font();
    f.setPointSizeF(f.pointSizeF() * 0.92);
    painter->setFont(f);
    painter->setPen(faint(palette()));
    const bool sorted = isSortIndicatorShown() && sortIndicatorSection() == section;
    const QRect area = rect.adjusted(6, 0, sorted ? -20 : -6, 0);
    const QString shown = QFontMetrics(f).elidedText(text, Qt::ElideRight, area.width());
    painter->drawText(QStyle::visualRect(layoutDirection(), rect, area),
                      static_cast<int>(QStyle::visualAlignment(layoutDirection(), Qt::AlignLeft | Qt::AlignVCenter)),
                      shown);
    if (sorted && area.width() > 0) {
        const int x = qMin(area.left() + QFontMetrics(f).horizontalAdvance(shown) + 10, rect.right() - 8);
        const QRect at = QStyle::visualRect(layoutDirection(), rect, QRect(x - 4, rect.center().y() - 4, 8, 8));
        painter->setPen(QPen(faint(palette()), 1.3, Qt::SolidLine, Qt::RoundCap, Qt::RoundJoin));
        painter->translate(QRectF(at).center());
        if (sortIndicatorOrder() == Qt::AscendingOrder)
            painter->rotate(180);
        painter->drawPolyline(QPolygonF{QPointF(-3, -1.5), QPointF(0, 1.5), QPointF(3, -1.5)});
    }
    painter->restore();
}

// --------------------------------------------------------------- splitter

namespace {
class Handle : public QSplitterHandle {
public:
    using QSplitterHandle::QSplitterHandle;

protected:
    void paintEvent(QPaintEvent *) override
    {
        // Larger than it looks: Qt adds margins to grab it by.
        QPainter(this).fillRect(contentsRect(), line(palette()));
    }
};
} // namespace

Splitter::Splitter(Qt::Orientation orientation, QWidget *parent) : QSplitter(orientation, parent)
{
    setHandleWidth(1);
    setChildrenCollapsible(false);
}

QSplitterHandle *Splitter::createHandle() { return new Handle(orientation(), this); }

// ----------------------------------------------------------------- search

SearchField::SearchField(QWidget *parent) : QLineEdit(parent)
{
    setFrame(false);
    setClearButtonEnabled(true);
    const QIcon icon = QIcon::fromTheme(QStringLiteral("search"), QIcon::fromTheme(QStringLiteral("edit-find")));
    if (icon.isNull())
        setTextMargins(8, 0, 4, 0);
    else
        addAction(icon, QLineEdit::LeadingPosition);
    // paintEvent() draws the background, rounded.
    QPalette p;
    p.setColor(QPalette::Base, Qt::transparent);
    setPalette(p);
}

QSize SearchField::sizeHint() const { return {300, fontMetrics().height() + 14}; }

void SearchField::paintEvent(QPaintEvent *event)
{
    {
        const QPalette pal = QApplication::palette();
        QPainter p(this);
        p.setRenderHint(QPainter::Antialiasing);
        p.setPen(QPen(hasFocus() ? pal.color(QPalette::Highlight) : line(pal), 1));
        p.setBrush(pal.color(QPalette::Base));
        p.drawRoundedRect(QRectF(rect()).adjusted(0.5, 0.5, -0.5, -0.5), Radius, Radius);
    }
    QLineEdit::paintEvent(event);
}

// ------------------------------------------------------------------ chips

constexpr int ChipIcon = 22;
constexpr int ChipArrow = 22;
constexpr int ChipPadding = 8;

Chip::Chip(const QIcon &icon, const QString &name, const QString &detail, QWidget *parent)
    : QToolButton(parent), m_name(name), m_detail(detail)
{
    setIcon(icon);
    // For assistive technology; paintEvent() draws the two parts.
    setText(name);
    setAccessibleName(name);
    setAccessibleDescription(detail);
    setPopupMode(QToolButton::MenuButtonPopup);
    setFocusPolicy(Qt::TabFocus);
    setAttribute(Qt::WA_Hover);
}

QFont Chip::detailFont() const
{
    QFont f = font();
    f.setPointSizeF(f.pointSizeF() * 0.88);
    return f;
}

QSize Chip::sizeHint() const
{
    const QFontMetrics small(detailFont());
    const int text = qMin(280, qMax(fontMetrics().horizontalAdvance(m_name), small.horizontalAdvance(m_detail)) + 2);
    return {ChipPadding + (icon().isNull() ? 0 : ChipIcon + 8) + text + ChipPadding + ChipArrow,
            fontMetrics().height() + small.height() + 10};
}

void Chip::paintEvent(QPaintEvent *)
{
    QPainter p(this);
    p.setRenderHint(QPainter::Antialiasing);
    const QPalette &pal = palette();
    const QColor base = pal.color(QPalette::Base);
    const QColor text = pal.color(QPalette::Text);
    p.setPen(QPen(hasFocus() ? pal.color(QPalette::Highlight) : mix(base, text, 0.2), 1));
    p.setBrush(mix(base, text, isDown() ? 0.12 : underMouse() ? 0.08 : 0.03));
    p.drawRoundedRect(QRectF(rect()).adjusted(0.5, 0.5, -0.5, -0.5), Radius, Radius);

    // Where the style opens the menu.
    QStyleOptionToolButton opt;
    initStyleOption(&opt);
    const QRect arrow = style()->subControlRect(QStyle::CC_ToolButton, &opt, QStyle::SC_ToolButtonMenu, this);
    p.save();
    p.setPen(QPen(faint(pal), 1.4, Qt::SolidLine, Qt::RoundCap, Qt::RoundJoin));
    p.translate(QRectF(arrow).center());
    p.drawPolyline(QPolygonF{QPointF(-3.5, -1.75), QPointF(0, 1.75), QPointF(3.5, -1.75)});
    p.restore();

    const auto place = [this](const QRect &r) { return QStyle::visualRect(layoutDirection(), rect(), r); };
    int x = ChipPadding;
    if (!icon().isNull()) {
        icon().paint(&p, place({x, (height() - ChipIcon) / 2, ChipIcon, ChipIcon}));
        x += ChipIcon + 8;
    }
    const QFontMetrics small(detailFont());
    const int width = this->width() - x - ChipPadding - ChipArrow;
    const int top = (height() - fontMetrics().height() - small.height()) / 2;
    const int flags = static_cast<int>(QStyle::visualAlignment(layoutDirection(), Qt::AlignLeft | Qt::AlignVCenter))
                      | Qt::TextSingleLine;
    p.setPen(text);
    p.drawText(place({x, top, width, fontMetrics().height()}), flags,
               fontMetrics().elidedText(m_name, Qt::ElideMiddle, width));
    p.setFont(detailFont());
    p.setPen(faint(pal));
    p.drawText(place({x, top + fontMetrics().height(), width, small.height()}), flags, m_detail);
}

} // namespace tern::look
