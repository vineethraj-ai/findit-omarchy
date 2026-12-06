#pragma once

#include "settings_store.h"

#include <QObject>
#include <QString>
#include <QVector>
#include <memory>

struct findit_engine;

// One highlighted range. field: 0 basename, 1 parent name, 2 full path.
// start/len are UTF-8 byte offsets within that field.
struct SearchSpan {
    quint16 atom = 0;
    quint16 field = 0;
    quint16 start = 0;
    quint16 len = 0;
};

struct SearchHit {
    quint32 fileId = 0;
    int score = 0;
    quint32 hitFlags = 0;
    quint32 fileFlags = 0;
    quint32 kind = 0;
    quint32 repoId = 0;
    quint64 size = 0;
    qint64 mtimeNs = 0;
    QString path;
    QString basename;
    QString parentDir;
    QVector<SearchSpan> spans;
};

// Deep copy of one findit_engine_search callback. Safe to queue across threads.
struct SearchBatch {
    quint64 queryId = 0;
    quint64 elapsedNs = 0;
    quint32 candidates = 0;
    quint32 scored = 0;
    quint32 atomCount = 0;
    quint32 filterError = 0;
    int error = 0;
    QVector<SearchHit> hits;
};

Q_DECLARE_METATYPE(SearchSpan)
Q_DECLARE_METATYPE(SearchHit)
Q_DECLARE_METATYPE(SearchBatch)

// RAII owner of findit_engine_t. Search runs on one worker thread. Each
// search() bumps a monotonic id, cancels the previous id with the lock-free
// C call, and the worker runs only the newest pending query. searchCompleted
// is emitted on the GUI thread and only for the id that is still current.
//
// findit_engine_cancel is never called while holding the engine mutex.
// compact() and reindex() run on the worker. recordOpen, setScope, setContext,
// snippets, history, repoInfo, volumes, and reloadConfig may run on the GUI
// thread under that mutex and must return without waiting for an in-flight
// search to finish (the search call does not hold the mutex).
//
// A log line containing "fs.inotify.max_user_watches" sets watcherDegraded.
// C-string pointers passed into findit_config_t stay alive for the engine
// lifetime; reload replaces them only after findit_engine_reload_config returns.
class EngineBridge : public QObject {
    Q_OBJECT
    Q_PROPERTY(int indexState READ indexState NOTIFY statusChanged)
    Q_PROPERTY(int lastError READ lastError NOTIFY statusChanged)
    Q_PROPERTY(quint32 fileCount READ fileCount NOTIFY statusChanged)
    Q_PROPERTY(quint64 walkFilesSeen READ walkFilesSeen NOTIFY statusChanged)
    Q_PROPERTY(QString statusMessage READ statusMessage NOTIFY statusChanged)
    Q_PROPERTY(bool watcherDegraded READ watcherDegraded NOTIFY statusChanged)
    Q_PROPERTY(bool indexing READ indexing NOTIFY statusChanged)
    Q_PROPERTY(QString activeScope READ activeScope NOTIFY scopeChanged)
    Q_PROPERTY(QString liveSocketPath READ liveSocketPath NOTIFY statusChanged)
    Q_PROPERTY(QString engineError READ engineError NOTIFY statusChanged)
    Q_PROPERTY(bool openOk READ openOk NOTIFY statusChanged)

public:
    explicit EngineBridge(QObject *parent = nullptr);
    ~EngineBridge() override;

    // appSupportDir empty selects SettingsStore::defaultAppSupportPath().
    // persist false is the in-memory engine (tests). liveSocketOverride empty
    // selects $XDG_RUNTIME_DIR/findit/live-index.sock when that path is at
    // most 103 bytes, otherwise <appSupportDir>/live-index.sock.
    bool open(const SettingsStore &settings, const QString &appSupportDir = {}, bool persist = true,
              const QString &liveSocketOverride = {});
    void close();

    int indexState() const { return m_indexState; }
    int lastError() const { return m_lastError; }
    quint32 fileCount() const { return m_fileCount; }
    quint64 walkFilesSeen() const { return m_walkFilesSeen; }
    QString statusMessage() const { return m_statusMessage; }
    bool watcherDegraded() const { return m_watcherDegraded; }
    bool indexing() const { return m_indexing; }
    QString activeScope() const { return m_activeScope; }
    QString liveSocketPath() const { return m_liveSocketPath; }
    QString engineError() const { return m_engineError; }
    bool openOk() const { return m_engine != nullptr; }
    quint64 latestQueryId() const;

    Q_INVOKABLE void search(const QString &query);
    Q_INVOKABLE void recordOpen(const QString &path);
    Q_INVOKABLE void setScope(const QString &absPath);
    Q_INVOKABLE void setContext(const QString &absPath);
    Q_INVOKABLE QVariantList contentSnippets(quint32 fileId, const QString &query);
    Q_INVOKABLE QVariantList history(quint32 fileId);
    Q_INVOKABLE QVariantMap repoInfo(quint32 repoId);
    Q_INVOKABLE QVariantList volumes();
    Q_INVOKABLE bool reloadConfig(const SettingsStore &settings);
    Q_INVOKABLE void reindex();
    Q_INVOKABLE void compact();

    static QString defaultLiveSocket(const QString &appSupportDir);

signals:
    void searchCompleted(SearchBatch batch);
    void statusChanged();
    void scopeChanged();
    void compactFinished(bool ok);

private:
    struct PendingQuery {
        quint64 id = 0;
        QByteArray utf8;
    };

    void ensureWorker();
    void applyStatus();
    void noteLog(const QString &message);
    bool storeConfig(const SettingsStore &settings);
    void stopLiveService();

    findit_engine *m_engine = nullptr;
    int m_indexState = 0;
    int m_lastError = 0;
    quint32 m_fileCount = 0;
    quint64 m_walkFilesSeen = 0;
    QString m_statusMessage;
    bool m_watcherDegraded = false;
    bool m_indexing = false;
    QString m_activeScope;
    QString m_liveSocketPath;
    QString m_engineError;
    bool m_persist = true;
    QString m_appSupportDir;

    // Retained C-string storage for findit_config_t.
    QByteArray m_supportUtf8;
    QByteArray m_ignoreUtf8;
    QVector<QByteArray> m_rootStorage;
    QVector<QByteArray> m_excludeNameStorage;
    QVector<QByteArray> m_excludePathStorage;
    QVector<const char *> m_rootPtrs;
    QVector<const char *> m_excludeNamePtrs;
    QVector<const char *> m_excludePathPtrs;

    // Worker thread, cancellation slot, and retired C-string storage.
    // Defined in engine_bridge.cpp. Every previous config buffer stays alive
    // until close(), so a pointer the engine retained cannot dangle.
    struct Private;
    std::unique_ptr<Private> m_private;
};
