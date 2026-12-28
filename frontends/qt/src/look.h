// The look shared by the windows: colors derived from the desktop's palette,
// and the few widgets Tern paints itself. No style sheets and no fixed
// colors, so it follows the color scheme and works with any Qt style.
#pragma once

#include <QHeaderView>
#include <QLineEdit>
#include <QPalette>
#include <QPersistentModelIndex>
#include <QPixmap>
#include <QSplitter>
#include <QToolButton>
#include <QTreeView>

namespace tern::look {

// Corner radius of rows, and of fields and chips.
constexpr qreal Radius = 6;

// `t` = 0 gives `a`, 1 gives `b`.
QColor mix(const QColor &a, const QColor &b, qreal t);
bool isDark(const QPalette &palette);
// Secondary text on `background`.
QColor faint(const QPalette &palette);
// Hairline between areas.
QColor line(const QPalette &palette);
// Flagged messages.
QColor flagged(const QPalette &palette);

// Background of a row: the accent color as a tint, so the text on it keeps
// its color. Stronger while the view has the focus.
void paintRow(QPainter *painter, const QRect &rect, const QPalette &palette, const QColor &background, bool selected,
              bool hovered, bool focused);

// Initials on a circle whose color is derived from the name, so a sender
// keeps the same color everywhere. Cached.
QPixmap avatar(const QString &name, const QString &email, int size, qreal dpr);

// Tern's own icons, for what the desktop's icon theme doesn't have (or if
// there is none). Follows light and dark.
void installIcons();

// Tree or list with rounded, tinted rows. The delegates paint contents only:
// they derive from RowDelegate or call contentOption().
class RowView : public QTreeView {
    Q_OBJECT
public:
    explicit RowView(QWidget *parent = nullptr);

    // Shown in the middle while there are no rows.
    void setEmptyText(const QString &text);

protected:
    void drawRow(QPainter *painter, const QStyleOptionViewItem &option, const QModelIndex &index) const override;
    void drawBranches(QPainter *painter, const QRect &rect, const QModelIndex &index) const override;
    void paintEvent(QPaintEvent *event) override;
    bool viewportEvent(QEvent *event) override;

private:
    void setHovered(const QModelIndex &index);
    void updateRow(const QModelIndex &index);

    QPersistentModelIndex m_hovered;
    QString m_emptyText;
};

// Takes out of `option` what RowView has painted already.
void contentOption(QStyleOptionViewItem *option);

// Column titles: small text on the list's background, no buttons.
class ColumnHeader : public QHeaderView {
    Q_OBJECT
public:
    explicit ColumnHeader(QWidget *parent = nullptr);
    QSize sizeHint() const override;

protected:
    void paintSection(QPainter *painter, const QRect &rect, int section) const override;
    void paintEvent(QPaintEvent *event) override;
};

// Splitter with a hairline for a handle (it can be grabbed next to it, too).
class Splitter : public QSplitter {
    Q_OBJECT
public:
    explicit Splitter(Qt::Orientation orientation, QWidget *parent = nullptr);

protected:
    QSplitterHandle *createHandle() override;
};

// Rounded search field with a magnifier.
class SearchField : public QLineEdit {
    Q_OBJECT
public:
    explicit SearchField(QWidget *parent = nullptr);
    QSize sizeHint() const override;

protected:
    void paintEvent(QPaintEvent *event) override;
};

// An attachment: icon, name and size; the arrow opens the menu.
class Chip : public QToolButton {
    Q_OBJECT
public:
    Chip(const QIcon &icon, const QString &name, const QString &detail, QWidget *parent = nullptr);
    QSize sizeHint() const override;
    QSize minimumSizeHint() const override { return sizeHint(); }

protected:
    void paintEvent(QPaintEvent *event) override;

private:
    QFont detailFont() const;
    QString m_name;
    QString m_detail;
};

} // namespace tern::look
