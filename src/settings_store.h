#pragma once

#include <QObject>
#include <QStringList>

// Atomic JSON settings at $XDG_CONFIG_HOME/findit/settings.json
// (or $HOME/.config/findit/settings.json). Tests pass an explicit file path.
// Every successful mutation saves immediately with QSaveFile and
// setDirectWriteFallback(false). schemaVersion is 1.
//
// First launch, when the file is missing, uses $HOME as the only root and the
// Linux excludes below. "/" is rejected, as are /proc, /sys, /dev, and /run.
// A rejected change leaves the previous value and sets validationError.
class SettingsStore : public QObject {
    Q_OBJECT
    Q_PROPERTY(QString path READ path CONSTANT)
    Q_PROPERTY(QStringList roots READ roots NOTIFY changed)
    Q_PROPERTY(QStringList excludeNames READ excludeNames WRITE setExcludeNames NOTIFY changed)
    Q_PROPERTY(QStringList excludePaths READ excludePaths WRITE setExcludePaths NOTIFY changed)
    Q_PROPERTY(bool indexHidden READ indexHidden WRITE setIndexHidden NOTIFY changed)
    Q_PROPERTY(bool indexContent READ indexContent WRITE setIndexContent NOTIFY changed)
    Q_PROPERTY(qulonglong contentMaxBytes READ contentMaxBytes WRITE setContentMaxBytes NOTIFY changed)
    Q_PROPERTY(bool indexTags READ indexTags WRITE setIndexTags NOTIFY changed)
    Q_PROPERTY(bool keepOfflineVolumes READ keepOfflineVolumes WRITE setKeepOfflineVolumes NOTIFY changed)
    Q_PROPERTY(int maxResults READ maxResults WRITE setMaxResults NOTIFY changed)
    Q_PROPERTY(QString windowMode READ windowMode WRITE setWindowMode NOTIFY changed)
    Q_PROPERTY(bool residentMode READ residentMode WRITE setResidentMode NOTIFY changed)
    Q_PROPERTY(bool enableLiveSocket READ enableLiveSocket WRITE setEnableLiveSocket NOTIFY changed)
    Q_PROPERTY(QString validationError READ validationError NOTIFY changed)
    Q_PROPERTY(QString ignoreFile READ ignoreFile NOTIFY changed)

public:
    // Empty filePath selects the XDG config location.
    explicit SettingsStore(const QString &filePath = {}, QObject *parent = nullptr);

    QString path() const { return m_path; }
    QStringList roots() const { return m_roots; }
    QStringList excludeNames() const { return m_excludeNames; }
    QStringList excludePaths() const { return m_excludePaths; }
    bool indexHidden() const { return m_indexHidden; }
    bool indexContent() const { return m_indexContent; }
    qulonglong contentMaxBytes() const { return m_contentMaxBytes; }
    bool indexTags() const { return m_indexTags; }
    bool keepOfflineVolumes() const { return m_keepOfflineVolumes; }
    int maxResults() const { return m_maxResults; }
    QString windowMode() const { return m_windowMode; }
    bool residentMode() const { return m_residentMode; }
    bool enableLiveSocket() const { return m_enableLiveSocket; }
    QString validationError() const { return m_validationError; }
    // $XDG_CONFIG_HOME/findit/ignore when that file exists, otherwise empty.
    QString ignoreFile() const;

    static QString defaultConfigPath();
    static QString defaultAppSupportPath();
    static QStringList defaultExcludeNames();
    static QStringList defaultExcludePaths();

    // Empty string when path is an acceptable absolute root.
    QString validateRoot(const QString &path) const;
    Q_INVOKABLE bool addRoot(const QString &path);
    Q_INVOKABLE bool removeRoot(const QString &path);
    Q_INVOKABLE bool addExcludePath(const QString &path);
    Q_INVOKABLE bool removeExcludePath(const QString &path);

    void setExcludeNames(const QStringList &names);
    void setExcludePaths(const QStringList &paths);
    void setIndexHidden(bool value);
    void setIndexContent(bool value);
    void setContentMaxBytes(qulonglong value);
    void setIndexTags(bool value);
    void setKeepOfflineVolumes(bool value);
    void setMaxResults(int value);
    // "overlay" or "window". Anything else is rejected.
    void setWindowMode(const QString &mode);
    void setResidentMode(bool value);
    void setEnableLiveSocket(bool value);

    bool load();
    bool save();

signals:
    void changed();

private:
    void applyDefaults();
    bool write();

    QString m_path;
    QStringList m_roots;
    QStringList m_excludeNames;
    QStringList m_excludePaths;
    bool m_indexHidden = false;
    bool m_indexContent = true;
    qulonglong m_contentMaxBytes = 2097152;
    bool m_indexTags = true;
    bool m_keepOfflineVolumes = true;
    int m_maxResults = 100;
    QString m_windowMode = QStringLiteral("overlay");
    bool m_residentMode = true;
    bool m_enableLiveSocket = true;
    QString m_validationError;
};
