#include "delegates.h"

#include "look.h"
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
    f.setWeight(QFont::DemiBold);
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
    look::contentOption(&opt);
    const bool heading = !index.parent().isValid();
    if (heading) {
        // The account: a heading over its folders, near them.
        opt.icon = {};
        opt.features &= ~QStyleOptionViewItem::HasDecoration;
        opt.rect.setTop(opt.rect.top() + headingSpace(index));
        opt.palette.setColor(QPalette::Text, look::faint(opt.palette));
    }
    const quint32 count = heading ? 0 : index.data(m_countRole).toUInt();
    const QStyle *style = opt.widget ? opt.widget->style() : QApplication::style();
    if (count == 0) {
        style->drawControl(QStyle::CE_ItemViewItem, &opt, painter, opt.widget);
        return;
    }

    // Leave room for the badge: the name is elided before it.
    const QSize badge = badgeSize(opt, count);
    const int margin = 12;
    const QRect textRect = style->subElementRect(QStyle::SE_ItemViewItemText, &opt, opt.widget);
    const int available = textRect.width() - badge.width() - 2 * margin;
    opt.text = opt.fontMetrics.elidedText(opt.text, Qt::ElideRight, qMax(0, available));
    style->drawControl(QStyle::CE_ItemViewItem, &opt, painter, opt.widget);

    const QRect r = QStyle::visualRect(opt.direction, opt.rect,
                                       QRect(opt.rect.right() - margin - badge.width() + 1,
                                             opt.rect.center().y() - badge.height() / 2 + 1, badge.width(),
                                             badge.height()));
    const QPalette &pal = opt.palette;
    painter->save();
    painter->setRenderHint(QPainter::Antialiasing);
    painter->setPen(Qt::NoPen);
    painter->setBrush(pal.color(QPalette::Active, QPalette::Highlight));
    painter->drawRoundedRect(r, r.height() / 2.0, r.height() / 2.0);
    painter->setPen(pal.color(QPalette::Active, QPalette::HighlightedText));
    painter->setFont(badgeFont(opt.font));
    painter->drawText(r, Qt::AlignCenter, badgeText(count));
    painter->restore();
}

int BadgeDelegate::headingSpace(const QModelIndex &index) { return index.row() == 0 ? 2 : 14; }

QSize BadgeDelegate::sizeHint(const QStyleOptionViewItem &option, const QModelIndex &index) const
{
    QSize s = QStyledItemDelegate::sizeHint(option, index);
    s.setHeight(qMax(s.height(), option.fontMetrics.height() + 11));
    if (!index.parent().isValid())
        s.rheight() += headingSpace(index);
    const quint32 count = index.data(m_countRole).toUInt();
    if (count > 0)
        s.rwidth() += badgeSize(option, count).width() + 24;
    return s;
}

void TableDelegate::initStyleOption(QStyleOptionViewItem *option, const QModelIndex &index) const
{
    QStyledItemDelegate::initStyleOption(option, index);
    look::contentOption(option);
    // After the palette is reset: the model's own text color.
    if (const QVariant color = index.data(Qt::ForegroundRole); color.isValid())
        option->palette.setColor(QPalette::Text, color.value<QColor>());
}

void TableDelegate::paint(QPainter *painter, const QStyleOptionViewItem &option, const QModelIndex &index) const
{
    QStyledItemDelegate::paint(painter, option, index);
    if (!index.data(MessageListModel::UnreadDotRole).toBool())
        return;
    // Alone in the middle of the cell, or small in the corner of the flag.
    const bool alone = !index.data(Qt::DecorationRole).isValid() && index.data(Qt::DisplayRole).toString().isEmpty();
    const QPointF middle = QRectF(option.rect).center();
    painter->save();
    painter->setRenderHint(QPainter::Antialiasing);
    painter->setPen(Qt::NoPen);
    // Not the option's palette: RowView hides the highlight in it.
    painter->setBrush(QApplication::palette().color(QPalette::Active, QPalette::Highlight));
    const qreal radius = alone ? 4 : 3;
    painter->drawEllipse(alone ? middle : middle + QPointF(7, -7), radius, radius);
    painter->restore();
}

QSize TableDelegate::sizeHint(const QStyleOptionViewItem &option, const QModelIndex &index) const
{
    QSize s = QStyledItemDelegate::sizeHint(option, index);
    s.setHeight(qMax(s.height(), option.fontMetrics.height() + 11));
    return s;
}

static constexpr int CardMargin = 9;
static constexpr int CardAvatar = 34;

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
    look::contentOption(&opt);
    const QStyle *style = opt.widget ? opt.widget->style() : QApplication::style();
    const Row *r = m_model->rowAt(index.row());
    if (!r) {
        // A section header sits right above its messages.
        opt.displayAlignment = Qt::AlignLeft | Qt::AlignBottom;
        opt.rect.adjust(CardMargin, 0, 0, -CardMargin / 2);
        opt.palette.setColor(QPalette::Text, look::faint(opt.palette));
        style->drawControl(QStyle::CE_ItemViewItem, &opt, painter, opt.widget);
        return;
    }

    const QColor text = opt.palette.color(QPalette::Text);
    const QColor faint = look::faint(opt.palette);
    QFont font = option.font;
    if (r->unread)
        font.setWeight(QFont::DemiBold);
    const QFontMetrics fm(font);
    const QFontMetrics plain(option.font);
    const int lineHeight = plain.height();
    const bool rtl = opt.direction == Qt::RightToLeft;

    painter->save();
    painter->setClipRect(opt.rect);
    const int icon = 16;
    QRect area = opt.rect.adjusted(CardMargin, CardMargin, -CardMargin, -CardMargin);
    // [dot] (avatar) text. Replies are indented.
    const int indent = icon + 2 + CardAvatar + 10 + 16 * static_cast<int>(qMin<quint32>(r->depth, 8));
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
        i.paint(painter, QStyle::visualRect(opt.direction, opt.rect, rect), Qt::AlignCenter);
    };

    const QString sender = m_model->correspondent(*r);
    const QRect face(top.left() - 10 - CardAvatar, opt.rect.center().y() - CardAvatar / 2 + 1, CardAvatar, CardAvatar);
    drawIcon({face.left() - icon - 1, face.center().y() - icon / 2 + 1, icon, icon}, unreadDot(opt.palette, r->unread));
    painter->drawPixmap(QStyle::visualRect(opt.direction, opt.rect, face).topLeft(),
                        look::avatar(sender, sender, CardAvatar, painter->device()->devicePixelRatioF()));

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
    draw(top, Qt::AlignLeft, font, text,
         r->threadSize > 1 ? QStringLiteral("%1  (%2)").arg(sender).arg(r->threadSize) : sender);

    // Second line: the subject takes what it needs, the text gets the rest.
    QString subject = r->subject.isEmpty() ? MessageListModel::tr("(no subject)") : r->subject;
    if (!r->folder.isEmpty())
        subject.prepend(r->folder + QStringLiteral(" › "));
    const QColor subjectColor = r->flagged ? look::flagged(opt.palette) : text;
    draw(bottom, Qt::AlignLeft, font, subjectColor, subject);
    const int used = fm.horizontalAdvance(subject) + 10;
    if (!r->snippet.isEmpty() && used + 40 < bottom.width())
        draw(bottom.adjusted(used, 0, 0, 0), Qt::AlignLeft, option.font, faint, r->snippet);
    painter->restore();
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
    const QColor color = palette.color(QPalette::Active, QPalette::Highlight);
    const QString key = color.name();
    auto it = cache.find(key);
    if (it == cache.end()) {
        QPixmap pm(size * 2, size * 2); // drawn at 2x, crisp on HiDPI
        pm.setDevicePixelRatio(2);
        pm.fill(Qt::transparent);
        QPainter p(&pm);
        p.setRenderHint(QPainter::Antialiasing);
        p.setPen(Qt::NoPen);
        p.setBrush(color);
        p.drawEllipse(QRectF(size / 2.0 - 4, size / 2.0 - 4, 8, 8));
        p.end();
        it = cache.insert(key, QIcon(pm));
    }
    return *it;
}

} // namespace tern
