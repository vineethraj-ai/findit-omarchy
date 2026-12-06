#pragma once

#include <QColor>
#include <QFileSystemWatcher>
#include <QHash>
#include <QLocalSocket>
#include <QObject>
#include <QProcess>
#include <QTimer>
#include <QVariantMap>

// Follows the Omarchy theme live: its whole palette, whether it is light or
// dark, Hyprland's window rounding as radius, and the shell's text size.
// Tests pass a temp directory, a fake hyprctl, their own event socket, and
// an optional shell.toml. An empty directory argument watches the real
// Omarchy paths; a non-empty directory never reads the user's shell.toml
// unless shellToml is passed.
//
// Fallback palette when colors.toml is missing: accent #FFD60A (black text
// on it), background #1a1b26, foreground #c0caf5, radius 0, textSize 12.
// colors() also supplies selection, lighter_background, muted,
// dark_foreground, red, green, yellow, orange, blue, magenta, and cyan.
class Theme : public QObject {
    Q_OBJECT
    Q_PROPERTY(QColor accent READ accent NOTIFY changed)
    Q_PROPERTY(QColor accentForeground READ accentForeground NOTIFY changed)
    Q_PROPERTY(QColor background READ background NOTIFY changed)
    Q_PROPERTY(QColor foreground READ foreground NOTIFY changed)
    Q_PROPERTY(QVariantMap colors READ colors NOTIFY changed)
    Q_PROPERTY(bool light READ light NOTIFY changed)
    Q_PROPERTY(int radius READ radius NOTIFY changed)
    Q_PROPERTY(int textSize READ textSize NOTIFY changed)

public:
    explicit Theme(const QString &currentDirectory = {}, QObject *parent = nullptr, const QString &hyprctl = {},
                   const QString &hyprlandEvents = {}, const QString &shellToml = {});
    ~Theme() override;

    QColor accent() const { return color("accent"); }
    QColor accentForeground() const;
    QColor background() const { return color("background"); }
    QColor foreground() const { return color("foreground"); }
    QVariantMap colors() const;
    bool light() const { return m_light; }
    int radius() const { return m_radius; }
    int textSize() const { return m_textSize; }

    struct Palette {
        QHash<QString, QColor> colors;
        bool light = false;
    };
    static Palette readThemeColors(const QString &path);
    // `[font] base-size`, clamped to 9..20. Missing or unreadable file is 12.
    static int readTextSize(const QString &shellTomlPath);

signals:
    void changed();

private:
    QColor color(const QString &key) const;
    void reload();
    void refreshRounding();

    QString m_directory;
    QString m_shellToml;
    QHash<QString, QColor> m_colors;
    bool m_light = false;
    int m_textSize = 12;
    QFileSystemWatcher m_watcher;
    QTimer m_debounce;
    QString m_hyprctl;
    int m_radius = 0;
    bool m_roundingAgain = false;
    QProcess m_roundingProcess;
    QTimer m_roundingTimeout;
    QLocalSocket m_events;
    QTimer m_reconnect;
};
