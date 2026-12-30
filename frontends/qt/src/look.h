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

#include <optional>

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

// Colors for highlighted source text, readable on light and dark.
enum class Ink { Blue, Orange, Green, Purple };
QColor ink(const QPalette &palette, Ink ink);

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
    // Never sideways: Qt would scroll the whole cell into view.
    void scrollTo(const QModelIndex &index, ScrollHint hint = EnsureVisible) override;

protected:
    void drawRow(QPainter *painter, const QStyleOptionViewItem &option, const QModelIndex &index) const override;
    void drawBranches(QPainter *painter, const QRect &rect, const QModelIndex &index) const override;
    void paintEvent(QPaintEvent *event) override;
    void focusInEvent(QFocusEvent *event) override;
    bool viewportEvent(QEvent *event) override;

private:
    void setHovered(const QModelIndex &index);
    void updateRow(const QModelIndex &index);

    QPersistentModelIndex m_hovered;
    QString m_emptyText;
};

// Takes out of `option` what RowView has painted already.
void contentOption(QStyleOptionViewItem *option);

// Column titles: small text on the list's background, no buttons. The columns
// always fill the width: dragging a border moves that border, as in a
// splitter, and one column takes up what the window gains or loses. (With
// Qt's own stretching column, its borders can't be dragged and the others
// move on the wrong side.)
class ColumnHeader : public QHeaderView {
    Q_OBJECT
public:
    struct Column {
        int width = 0;         // as the user wants it
        int standardWidth = 0; // before the user changed it
        bool fixed = false;    // an icon
    };

    explicit ColumnHeader(QWidget *parent = nullptr);
    QSize sizeHint() const override;

    // One entry per section; the width of `fill` is ignored. Without columns
    // the sections are left to QHeaderView.
    void setColumns(const QList<Column> &columns, int fill);
    const QList<Column> &columns() const { return m_columns; }
    int fillColumn() const { return m_fill; }

Q_SIGNALS:
    // By the user.
    void widthsChanged();

protected:
    void paintSection(QPainter *painter, const QRect &rect, int section) const override;
    void paintEvent(QPaintEvent *event) override;
    void resizeEvent(QResizeEvent *event) override;
    bool viewportEvent(QEvent *event) override;
    void mousePressEvent(QMouseEvent *event) override;
    void mouseMoveEvent(QMouseEvent *event) override;
    void mouseReleaseEvent(QMouseEvent *event) override;
    void contextMenuEvent(QContextMenuEvent *event) override;

private:
    // A border that can be dragged, and the columns that give and take.
    struct Grip {
        int x = 0;
        int before = -1;
        int after = -1;
    };
    QList<Grip> grips() const;
    int minimumWidth(int section) const;
    void layOut();
    void apply(const QList<int> &widths);
    void drag(int x);

    QList<Column> m_columns;
    int m_fill = -1;
    bool m_hovered = false;
    // While dragging: where it began.
    std::optional<Grip> m_drag;
    int m_dragX = 0;
    QList<int> m_dragWidths;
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
