#include "delegates.h"

#include "messagelistmodel.h"

#include <QApplication>
#include <QHash>
#include <QPainter>
#include <QPainterPath>

namespace tern {

BadgeDelegate::BadgeDelegate(int countRole, QObject *parent) : QStyledItemDelegate(parent), m_countRole(countRole) {}

static QString badgeText(quint32 count) { return count > 9999 ? QStringLiteral("9999+") : QString::number(count); }

static QFont badgeFont(const QFont &base)
{
    QFont f = base;
    f.setBold(true);
    f.setPointSizeF(f.pointSizeF() * 0.85);
    return f;
}

QSize BadgeDelegate::badgeSize(const QStyleOptionViewItem &option, quint32 count) const
{
    const QFontMetrics fm(badgeFont(option.font));
    const int h = fm.height() + 2;
    // At least round: a single digit is a circle.
    return {qMax(h, fm.horizontalAdvance(badgeText(count)) + h / 2 + 4), h};
}

void BadgeDelegate::paint(QPainter *painter, const QStyleOptionViewItem &option, const QModelIndex &index) const
{
    QStyleOptionViewItem opt(option);
    initStyleOption(&opt, index);
    const quint32 count = index.data(m_countRole).toUInt();
    const QStyle *style = opt.widget ? opt.widget->style() : QApplication::style();
    if (count == 0) {
        style->drawControl(QStyle::CE_ItemViewItem, &opt, painter, opt.widget);
        return;
    }

    // Leave room for the badge: the name is elided before it.
    const QSize badge = badgeSize(opt, count);
    const int margin = 6;
    const QRect textRect = style->subElementRect(QStyle::SE_ItemViewItemText, &opt, opt.widget);
    const int available = textRect.width() - badge.width() - 2 * margin;
    opt.text = opt.fontMetrics.elidedText(opt.text, Qt::ElideRight, qMax(0, available));
    style->drawControl(QStyle::CE_ItemViewItem, &opt, painter, opt.widget);

    const QRect r(opt.rect.right() - margin - badge.width(), opt.rect.center().y() - badge.height() / 2 + 1,
                  badge.width(), badge.height());
    const bool selected = opt.state & QStyle::State_Selected;
    const QPalette &pal = opt.palette;
    // On a selected row the colors swap, so the badge stays visible.
    const QColor bg = selected ? pal.color(QPalette::HighlightedText) : pal.color(QPalette::Highlight);
    const QColor fg = selected ? pal.color(QPalette::Highlight) : pal.color(QPalette::HighlightedText);
    painter->save();
    painter->setRenderHint(QPainter::Antialiasing);
    painter->setPen(Qt::NoPen);
    painter->setBrush(bg);
    painter->drawRoundedRect(r, r.height() / 2.0, r.height() / 2.0);
    painter->setPen(fg);
    painter->setFont(badgeFont(opt.font));
    painter->drawText(r, Qt::AlignCenter, badgeText(count));
    painter->restore();
}

QSize BadgeDelegate::sizeHint(const QStyleOptionViewItem &option, const QModelIndex &index) const
{
    QSize s = QStyledItemDelegate::sizeHint(option, index);
    const quint32 count = index.data(m_countRole).toUInt();
    if (count > 0)
        s.rwidth() += badgeSize(option, count).width() + 12;
    return s;
}

static constexpr int CardMargin = 6;

CardDelegate::CardDelegate(const MessageListModel *model, QObject *parent) : QStyledItemDelegate(parent), m_model(model)
{
}

QSize CardDelegate::sizeHint(const QStyleOptionViewItem &option, const QModelIndex &) const
{
    // The same for all rows, section headers too: the view asks only once.
    return {200, 2 * QFontMetrics(option.font).height() + 2 * CardMargin + 2};
}

void CardDelegate::paint(QPainter *painter, const QStyleOptionViewItem &option, const QModelIndex &index) const
{
    QStyleOptionViewItem opt(option);
    initStyleOption(&opt, index);
    const QStyle *style = opt.widget ? opt.widget->style() : QApplication::style();
    const Row *r = m_model->rowAt(index.row());
    if (!r) {
        // A section header sits right above its messages.
        opt.displayAlignment = Qt::AlignLeft | Qt::AlignBottom;
        opt.rect.adjust(0, 0, 0, -CardMargin / 2);
        style->drawControl(QStyle::CE_ItemViewItem, &opt, painter, opt.widget);
        return;
    }

    // Selection and hover as the style draws them, then our own content.
    style->drawPrimitive(QStyle::PE_PanelItemViewItem, &opt, painter, opt.widget);
    const bool selected = opt.state & QStyle::State_Selected;
    const auto group = !(opt.state & QStyle::State_Enabled) ? QPalette::Disabled
                       : opt.state & QStyle::State_Active   ? QPalette::Active
                                                            : QPalette::Inactive;
    const QColor text = opt.palette.color(group, selected ? QPalette::HighlightedText : QPalette::Text);
    QColor faint = selected ? text : opt.palette.color(group, QPalette::PlaceholderText);
    if (selected)
        faint.setAlphaF(0.75F);
    QFont font = option.font;
    font.setBold(r->unread);
    const QFontMetrics fm(font);
    const QFontMetrics plain(option.font);
    const int lineHeight = plain.height();
    const bool rtl = opt.direction == Qt::RightToLeft;

    painter->save();
    painter->setClipRect(opt.rect);
    const int icon = 16;
    QRect area = opt.rect.adjusted(CardMargin, CardMargin, -CardMargin, -CardMargin);
    const int indent = icon + 4 + 12 * static_cast<int>(qMin<quint32>(r->depth, 12));
    QRect top(area.left() + indent, area.top(), area.width() - indent, lineHeight);
    QRect bottom = top.translated(0, lineHeight + 2);
    // `rect` is laid out left to right; mirrored for right-to-left.
    auto draw = [&](const QRect &rect, Qt::Alignment align, const QFont &f, const QColor &color, const QString &s) {
        painter->setFont(f);
        painter->setPen(color);
        const QRect mirrored = QStyle::visualRect(opt.direction, opt.rect, rect);
        painter->drawText(mirrored, static_cast<int>(QStyle::visualAlignment(opt.direction, align | Qt::AlignVCenter)
                                                     | Qt::TextSingleLine | (rtl ? Qt::TextForceRightToLeft : 0)),
                          QFontMetrics(f).elidedText(s, Qt::ElideRight, rect.width()));
    };
    auto drawIcon = [&](const QRect &rect, const QIcon &i) {
        i.paint(painter, QStyle::visualRect(opt.direction, opt.rect, rect), Qt::AlignCenter,
                selected ? QIcon::Selected : QIcon::Normal);
    };

    drawIcon({top.left() - icon - 4, top.center().y() - icon / 2 + 1, icon, icon}, unreadDot(opt.palette, r->unread));

    // First line, from the right: date, state icons, then the sender.
    const QString date = m_model->dateText(*r);
    const int dateWidth = plain.horizontalAdvance(date) + 1;
    draw({top.right() - dateWidth + 1, top.top(), dateWidth, lineHeight}, Qt::AlignRight, option.font, faint, date);
    top.setRight(top.right() - dateWidth - 8);
    auto state = [&](const QString &name, const QString &glyph) {
        const int width = QIcon::hasThemeIcon(name) ? icon : plain.horizontalAdvance(glyph) + 2;
        const QRect rect(top.right() - width + 1, top.top(), width, lineHeight);
        if (QIcon::hasThemeIcon(name))
            drawIcon(rect, QIcon::fromTheme(name));
        else
            draw(rect, Qt::AlignCenter, option.font, text, glyph);
        top.setRight(top.right() - width - 4);
    };
    if (r->encrypted)
        state(QStringLiteral("document-encrypted"), QStringLiteral("🔒"));
    else if (r->hasAttachments)
        state(QStringLiteral("mail-attachment"), QStringLiteral("📎"));
    if (r->flagged)
        state(QStringLiteral("flag"), QStringLiteral("★"));
    if (r->answered)
        state(QStringLiteral("mail-replied"), QStringLiteral("↩"));
    if (r->forwarded)
        state(QStringLiteral("mail-forwarded"), QStringLiteral("↪"));
    QString sender = m_model->correspondent(*r);
    if (r->threadSize > 1)
        sender += QStringLiteral("  [%1]").arg(r->threadSize);
    draw(top, Qt::AlignLeft, font, text, sender);

    // Second line: the subject takes what it needs, the text gets the rest.
    QString subject = r->subject.isEmpty() ? MessageListModel::tr("(no subject)") : r->subject;
    if (!r->folder.isEmpty())
        subject.prepend(r->folder + QStringLiteral(" › "));
    const QColor subjectColor = r->flagged && !selected ? QColor(0xc0, 0x39, 0x2b) : text;
    draw(bottom, Qt::AlignLeft, font, subjectColor, subject);
    const int used = fm.horizontalAdvance(subject) + 10;
    if (!r->snippet.isEmpty() && used + 40 < bottom.width())
        draw(bottom.adjusted(used, 0, 0, 0), Qt::AlignLeft, option.font, faint, r->snippet);
    painter->restore();

    if (opt.state & QStyle::State_HasFocus) {
        QStyleOptionFocusRect focus;
        focus.QStyleOption::operator=(opt);
        focus.backgroundColor = opt.palette.color(group, selected ? QPalette::Highlight : QPalette::Base);
        style->drawPrimitive(QStyle::PE_FrameFocusRect, &focus, painter, opt.widget);
    }
}

QIcon unreadDot(const QPalette &palette, bool unread)
{
    // Cached per color: the list asks for it on every repaint.
    static QHash<QString, QIcon> cache;
    static QIcon none;
    const int size = 16;
    if (!unread) {
        if (none.isNull()) {
            QPixmap pm(size, size);
            pm.fill(Qt::transparent);
            none = QIcon(pm);
        }
        return none;
    }
    const QColor color = palette.color(QPalette::Highlight);
    // A ring in the base color keeps the dot visible on a selected row,
    // whose background is the same accent color.
    const QColor ring = palette.color(QPalette::Base);
    const QString key = color.name() + ring.name();
    auto it = cache.find(key);
    if (it == cache.end()) {
        QPixmap pm(size * 2, size * 2); // drawn at 2x, crisp on HiDPI
        pm.setDevicePixelRatio(2);
        pm.fill(Qt::transparent);
        QPainter p(&pm);
        p.setRenderHint(QPainter::Antialiasing);
        p.setPen(QPen(ring, 1.5));
        p.setBrush(color);
        p.drawEllipse(QRectF(size / 2.0 - 4.5, size / 2.0 - 4.5, 9, 9));
        p.end();
        it = cache.insert(key, QIcon(pm));
    }
    return *it;
}

} // namespace tern
