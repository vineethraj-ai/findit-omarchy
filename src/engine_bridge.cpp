#include "engine_bridge.h"

#include "findit.h"

#include <QByteArray>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QJsonValue>
#include <QMetaObject>
#include <QString>
#include <QVariantList>
#include <QVariantMap>

#include <atomic>
#include <condition_variable>
#include <cstdint>
#include <cstring>
#include <limits>
#include <mutex>
#include <optional>
#include <thread>
#include <utility>
#include <vector>

namespace bridge_detail {

struct ConfigBuffers {
    QByteArray supportUtf8;
    QByteArray ignoreUtf8;
    QVector<QByteArray> roots;
    QVector<QByteArray> excludeNames;
    QVector<QByteArray> excludePaths;
    QVector<const char *> rootPtrs;
    QVector<const char *> excludeNamePtrs;
    QVector<const char *> excludePathPtrs;
};

struct StatusUpdate {
    int state = 0;
    int lastError = 0;
    quint32 fileCount = 0;
    quint64 walkFilesSeen = 0;
    QString message;
    bool indexing = false;
};

} // namespace bridge_detail

namespace {

using bridge_detail::ConfigBuffers;
using bridge_detail::StatusUpdate;

struct SearchCapture {
    quint64 id = 0;
    SearchBatch batch;
    bool called = false;
};

std::atomic<EngineBridge *> g_logOwner {nullptr};
findit_status_cb g_statusCb = nullptr;
findit_log_cb g_logCb = nullptr;

void rebuildPtrs(const QVector<QByteArray> &storage, QVector<const char *> &ptrs)
{
    ptrs.resize(storage.size());
    for (int i = 0; i < storage.size(); ++i)
        ptrs[i] = storage.at(i).constData();
}

void fillStorage(const QStringList &values, QVector<QByteArray> &storage, QVector<const char *> &ptrs)
{
    storage.clear();
    storage.reserve(values.size());
    for (const QString &value : values)
        storage.push_back(value.toUtf8());
    rebuildPtrs(storage, ptrs);
}

ConfigBuffers buildBuffers(const QString &appSupportDir, const SettingsStore &settings)
{
    ConfigBuffers buffers;
    buffers.supportUtf8 = appSupportDir.toUtf8();
    const QString ignore = settings.ignoreFile();
    if (!ignore.isEmpty())
        buffers.ignoreUtf8 = ignore.toUtf8();
    fillStorage(settings.roots(), buffers.roots, buffers.rootPtrs);
    fillStorage(settings.excludeNames(), buffers.excludeNames, buffers.excludeNamePtrs);
    fillStorage(settings.excludePaths(), buffers.excludePaths, buffers.excludePathPtrs);
    return buffers;
}

// Pointers in the result borrow the QByteArray / QVector arguments. Those
// objects must outlive findit_engine_new / findit_engine_reload_config.
findit_config_t makeConfig(const QByteArray &supportUtf8, const QByteArray &ignoreUtf8,
                           const QVector<const char *> &rootPtrs, const QVector<const char *> &excludeNamePtrs,
                           const QVector<const char *> &excludePathPtrs, const SettingsStore &settings, bool persist)
{
    findit_config_t cfg {};
    cfg.app_support_dir = supportUtf8.isEmpty() ? nullptr : supportUtf8.constData();
    cfg.roots = rootPtrs.isEmpty() ? nullptr : rootPtrs.constData();
    cfg.root_count = size_t(rootPtrs.size());
    cfg.exclude_names = excludeNamePtrs.isEmpty() ? nullptr : excludeNamePtrs.constData();
    cfg.exclude_name_count = size_t(excludeNamePtrs.size());
    cfg.exclude_paths = excludePathPtrs.isEmpty() ? nullptr : excludePathPtrs.constData();
    cfg.exclude_path_count = size_t(excludePathPtrs.size());
    cfg.index_applications = false;
    cfg.index_hidden_files = settings.indexHidden();
    const int maxResults = settings.maxResults();
    cfg.max_results = maxResults > 0 ? uint32_t(maxResults) : 0u;
    cfg.shortlist_max = 0;
    cfg.use_frizbee = false;
    cfg.index_entire_disk = false;
    cfg.ignore_file = ignoreUtf8.isEmpty() ? nullptr : ignoreUtf8.constData();
    cfg.persist = persist;
    cfg.bookmark_names = nullptr;
    cfg.bookmark_paths = nullptr;
    cfg.bookmark_count = 0;
    cfg.index_content = settings.indexContent();
    cfg.content_max_bytes = settings.contentMaxBytes();
    cfg.keep_offline_volumes = settings.keepOfflineVolumes();
    cfg.include_exts = nullptr;
    cfg.include_ext_count = 0;
    cfg.exclude_exts = nullptr;
    cfg.exclude_ext_count = 0;
    cfg.index_tags = settings.indexTags();
    cfg.index_semantic = false;
    cfg.external_content = false;
    return cfg;
}

findit_config_t makeConfig(const ConfigBuffers &buffers, const SettingsStore &settings, bool persist)
{
    return makeConfig(buffers.supportUtf8, buffers.ignoreUtf8, buffers.rootPtrs, buffers.excludeNamePtrs,
                      buffers.excludePathPtrs, settings, persist);
}

bool rangeOk(uint32_t off, uint32_t len, size_t total)
{
    return size_t(off) <= total && size_t(len) <= total - size_t(off);
}

QString parentDirFrom(const QByteArray &pathBytes, uint32_t basenameOff)
{
    if (pathBytes.isEmpty() || basenameOff == 0 || basenameOff > uint32_t(pathBytes.size()))
        return {};
    int end = int(basenameOff);
    if (end > 0 && pathBytes.at(end - 1) == '/')
        --end;
    if (end == 0 && pathBytes.at(0) == '/')
        return QStringLiteral("/");
    if (end <= 0)
        return {};
    return QString::fromUtf8(pathBytes.constData(), end);
}

SearchBatch decodeHits(quint64 id, findit_err_t err, const findit_hits_t *hits)
{
    SearchBatch batch;
    batch.queryId = id;
    batch.error = int(err);
    if (!hits)
        return batch;

    batch.queryId = hits->query_id;
    batch.elapsedNs = hits->elapsed_ns;
    batch.candidates = hits->candidates;
    batch.scored = hits->scored;
    batch.atomCount = hits->atom_count;
    batch.filterError = hits->filter_error;
    if (!hits->items || hits->count == 0)
        return batch;

    const size_t count = hits->count;
    batch.hits.reserve(int(std::min(count, size_t(std::numeric_limits<int>::max()))));
    const size_t blobLen = hits->path_blob ? hits->path_blob_len : 0;
    for (size_t i = 0; i < count; ++i) {
        const findit_hit_t &src = hits->items[i];
        SearchHit hit;
        hit.fileId = src.file_id;
        hit.score = int(src.score);
        hit.hitFlags = src.flags;
        hit.fileFlags = src.file_flags;
        hit.kind = src.kind;
        hit.repoId = src.repo_id;
        hit.size = src.size;
        hit.mtimeNs = src.mtime_ns;

        QByteArray pathBytes;
        if (hits->path_blob && src.path_len > 0 && src.path_len <= uint32_t(std::numeric_limits<int>::max())
            && rangeOk(src.path_off, src.path_len, blobLen)) {
            pathBytes = QByteArray(hits->path_blob + src.path_off, int(src.path_len));
            hit.path = QString::fromUtf8(pathBytes);
        }
        if (src.basename_len > 0 && src.basename_len <= uint32_t(std::numeric_limits<int>::max())
            && rangeOk(src.basename_off, src.basename_len, size_t(pathBytes.size()))) {
            hit.basename = QString::fromUtf8(pathBytes.constData() + src.basename_off, int(src.basename_len));
        }
        hit.parentDir = parentDirFrom(pathBytes, src.basename_off);

        if (hits->spans && src.spans_len > 0 && rangeOk(src.spans_off, src.spans_len, hits->spans_count)) {
            hit.spans.reserve(int(src.spans_len));
            for (uint32_t s = 0; s < src.spans_len; ++s) {
                const findit_span_t &span = hits->spans[size_t(src.spans_off) + s];
                SearchSpan copy;
                copy.atom = span.atom;
                copy.field = span.field;
                copy.start = span.start;
                copy.len = span.len;
                hit.spans.push_back(copy);
            }
        }
        batch.hits.push_back(std::move(hit));
    }
    return batch;
}

void searchThunk(void *user, findit_err_t err, const findit_hits_t *hits)
{
    auto *capture = static_cast<SearchCapture *>(user);
    capture->called = true;
    capture->batch = decodeHits(capture->id, err, hits);
}

QVariantList parseJsonArray(const char *json)
{
    if (!json || json[0] == '\0')
        return {};
    const QJsonDocument doc = QJsonDocument::fromJson(QByteArray(json));
    if (!doc.isArray())
        return {};
    QVariantList list;
    const QJsonArray array = doc.array();
    list.reserve(array.size());
    for (const QJsonValue &value : array) {
        if (value.isObject())
            list.push_back(value.toObject().toVariantMap());
        else
            list.push_back(value.toVariant());
    }
    return list;
}

QVariantMap parseJsonObject(const char *json)
{
    if (!json || json[0] == '\0')
        return {};
    const QJsonDocument doc = QJsonDocument::fromJson(QByteArray(json));
    if (!doc.isObject())
        return {};
    return doc.object().toVariantMap();
}

class FreedString {
public:
    explicit FreedString(char *ptr = nullptr)
        : m_ptr(ptr)
    {
    }
    ~FreedString()
    {
        if (m_ptr)
            findit_string_free(m_ptr);
    }
    FreedString(const FreedString &) = delete;
    FreedString &operator=(const FreedString &) = delete;
    char *get() const { return m_ptr; }
    char **out() { return &m_ptr; }

private:
    char *m_ptr = nullptr;
};

} // namespace

using bridge_detail::ConfigBuffers;
using bridge_detail::StatusUpdate;

struct EngineBridge::Private {
    std::mutex mu;
    std::condition_variable cv;
    bool stop = false;
    std::optional<PendingQuery> pending;
    bool reindexRequested = false;
    bool compactRequested = false;
    std::atomic<quint64> latestQueryId {0};
    int users = 0;
    std::vector<QVector<QByteArray>> retired;
    std::thread worker;
    StatusUpdate status;
    bool statusPending = false;
    bool acceptStatus = false;
    bool logInstalled = false;

    findit_engine *retain(EngineBridge *self)
    {
        std::lock_guard lock(mu);
        if (stop || !self->m_engine)
            return nullptr;
        ++users;
        return self->m_engine;
    }

    // Cancel must run even while close() has set stop, but never after the
    // pointer is cleared. The user count keeps free() behind this call.
    findit_engine *retainForCancel(EngineBridge *self)
    {
        std::lock_guard lock(mu);
        if (!self->m_engine)
            return nullptr;
        ++users;
        return self->m_engine;
    }

    void release()
    {
        std::lock_guard lock(mu);
        if (users > 0)
            --users;
        if (users == 0)
            cv.notify_all();
    }

    static void takeBytes(QVector<QByteArray> &dst, QByteArray &src)
    {
        if (!src.isNull() || !src.isEmpty())
            dst.push_back(std::move(src));
        src = QByteArray();
    }

    static void takeBytes(QVector<QByteArray> &dst, QVector<QByteArray> &src)
    {
        for (QByteArray &item : src)
            dst.push_back(std::move(item));
        src.clear();
    }

    void retireMembers(EngineBridge *self)
    {
        QVector<QByteArray> generation;
        takeBytes(generation, self->m_supportUtf8);
        takeBytes(generation, self->m_ignoreUtf8);
        takeBytes(generation, self->m_rootStorage);
        takeBytes(generation, self->m_excludeNameStorage);
        takeBytes(generation, self->m_excludePathStorage);
        self->m_rootPtrs.clear();
        self->m_excludeNamePtrs.clear();
        self->m_excludePathPtrs.clear();
        if (!generation.isEmpty())
            retired.push_back(std::move(generation));
    }

    void retireLoose(ConfigBuffers &&buffers)
    {
        QVector<QByteArray> generation;
        takeBytes(generation, buffers.supportUtf8);
        takeBytes(generation, buffers.ignoreUtf8);
        takeBytes(generation, buffers.roots);
        takeBytes(generation, buffers.excludeNames);
        takeBytes(generation, buffers.excludePaths);
        if (!generation.isEmpty())
            retired.push_back(std::move(generation));
    }

    void install(EngineBridge *self, ConfigBuffers &&buffers)
    {
        retireMembers(self);
        self->m_supportUtf8 = std::move(buffers.supportUtf8);
        self->m_ignoreUtf8 = std::move(buffers.ignoreUtf8);
        self->m_rootStorage = std::move(buffers.roots);
        self->m_excludeNameStorage = std::move(buffers.excludeNames);
        self->m_excludePathStorage = std::move(buffers.excludePaths);
        rebuildPtrs(self->m_rootStorage, self->m_rootPtrs);
        rebuildPtrs(self->m_excludeNameStorage, self->m_excludeNamePtrs);
        rebuildPtrs(self->m_excludePathStorage, self->m_excludePathPtrs);
    }
};

EngineBridge::EngineBridge(QObject *parent)
    : QObject(parent)
    , m_private(std::make_unique<Private>())
{
    qRegisterMetaType<SearchSpan>();
    qRegisterMetaType<SearchHit>();
    qRegisterMetaType<SearchBatch>();

    static std::once_flag callbacksOnce;
    std::call_once(callbacksOnce, [] {
        g_statusCb = [](void *user, const findit_status_t *status) {
            if (!user || !status)
                return;
            auto *self = static_cast<EngineBridge *>(user);
            const int state = int(status->state);
            StatusUpdate update;
            update.state = state;
            update.lastError = int(status->last_error);
            update.fileCount = status->file_count;
            update.walkFilesSeen = status->walk_files_seen;
            update.message = QString::fromUtf8(status->message);
            update.indexing = state == FINDIT_INDEX_LOADING || state == FINDIT_INDEX_WALKING
                || state == FINDIT_INDEX_REFRESHING;
            {
                std::lock_guard lock(self->m_private->mu);
                if (!self->m_private->acceptStatus)
                    return;
                self->m_private->status = std::move(update);
                self->m_private->statusPending = true;
            }
            QMetaObject::invokeMethod(self, [self] { self->applyStatus(); }, Qt::QueuedConnection);
        };
        g_logCb = [](void *user, findit_log_level_t, const char *msg) {
            if (!user || !msg)
                return;
            if (std::strstr(msg, "fs.inotify.max_user_watches") == nullptr)
                return;
            auto *self = static_cast<EngineBridge *>(user);
            const QString message = QString::fromUtf8(msg);
            QMetaObject::invokeMethod(self, [self, message] { self->noteLog(message); }, Qt::QueuedConnection);
        };
    });
}

EngineBridge::~EngineBridge()
{
    close();
}

QString EngineBridge::defaultLiveSocket(const QString &appSupportDir)
{
    const QByteArray xdg = qgetenv("XDG_RUNTIME_DIR");
    if (!xdg.isEmpty()) {
        const QString dir = QString::fromUtf8(xdg);
        if (dir.startsWith(QLatin1Char('/'))) {
            const QString path = dir + QStringLiteral("/findit/live-index.sock");
            if (path.toUtf8().size() <= 103)
                return path;
        }
    }
    return appSupportDir + QStringLiteral("/live-index.sock");
}

bool EngineBridge::open(const SettingsStore &settings, const QString &appSupportDir, bool persist,
                        const QString &liveSocketOverride)
{
    if (m_engine)
        close();

    m_persist = persist;
    m_appSupportDir = appSupportDir.isEmpty() ? SettingsStore::defaultAppSupportPath() : appSupportDir;
    m_engineError.clear();
    m_watcherDegraded = false;

    if (!storeConfig(settings)) {
        m_engineError = QStringLiteral("findit config failed");
        emit statusChanged();
        return false;
    }

    // Member pointer vectors are complete before new() and are not resized
    // until that call returns.
    const findit_config_t cfg = makeConfig(m_supportUtf8, m_ignoreUtf8, m_rootPtrs, m_excludeNamePtrs,
                                           m_excludePathPtrs, settings, m_persist);

    g_logOwner.store(this, std::memory_order_release);
    findit_set_log_cb(g_logCb, this);
    m_private->logInstalled = true;
    {
        std::lock_guard lock(m_private->mu);
        m_private->acceptStatus = true;
    }

    findit_err_t err = FINDIT_OK;
    findit_engine *created = findit_engine_new(&cfg, g_statusCb, this, &err);
    if (!created) {
        {
            std::lock_guard lock(m_private->mu);
            m_private->acceptStatus = false;
            m_private->statusPending = false;
        }
        m_indexing = false;
        m_engineError = QStringLiteral("findit_engine_new failed (%1)").arg(int(err));
        emit statusChanged();
        return false;
    }

    {
        std::lock_guard lock(m_private->mu);
        m_engine = created;
        m_private->stop = false;
    }

    if (settings.enableLiveSocket()) {
        const QString socket = liveSocketOverride.isEmpty() ? defaultLiveSocket(m_appSupportDir)
                                                           : liveSocketOverride;
        const QByteArray socketUtf8 = socket.toUtf8();
        if (findit_engine_live_service(created, socketUtf8.constData()) == FINDIT_OK)
            m_liveSocketPath = socket;
        else
            m_liveSocketPath.clear();
    } else {
        m_liveSocketPath.clear();
    }

    ensureWorker();
    emit statusChanged();
    return true;
}

void EngineBridge::close()
{
    if (m_private->logInstalled) {
        EngineBridge *expected = this;
        if (g_logOwner.compare_exchange_strong(expected, nullptr, std::memory_order_acq_rel))
            findit_set_log_cb(nullptr, nullptr);
        m_private->logInstalled = false;
    }

    bool droppedCompact = false;
    {
        std::lock_guard lock(m_private->mu);
        m_private->acceptStatus = false;
        m_private->statusPending = false;
        if (!m_engine && !m_private->worker.joinable())
            return;
        m_private->stop = true;
        droppedCompact = m_private->compactRequested;
    }
    m_private->cv.notify_all();

    stopLiveService();

    if (m_private->worker.joinable())
        m_private->worker.join();

    findit_engine *eng = nullptr;
    {
        std::unique_lock lock(m_private->mu);
        m_private->cv.wait(lock, [this] { return m_private->users == 0; });
        eng = m_engine;
        m_engine = nullptr;
        m_private->pending.reset();
        if (m_private->compactRequested)
            droppedCompact = true;
        m_private->reindexRequested = false;
        m_private->compactRequested = false;
        m_private->stop = false;
    }

    if (eng)
        findit_engine_free(eng);

    m_private->retired.clear();
    m_supportUtf8.clear();
    m_ignoreUtf8.clear();
    m_rootStorage.clear();
    m_excludeNameStorage.clear();
    m_excludePathStorage.clear();
    m_rootPtrs.clear();
    m_excludeNamePtrs.clear();
    m_excludePathPtrs.clear();
    m_indexing = false;
    m_liveSocketPath.clear();
    emit statusChanged();

    if (droppedCompact) {
        QMetaObject::invokeMethod(this, [this] { emit compactFinished(false); }, Qt::QueuedConnection);
    }
}

quint64 EngineBridge::latestQueryId() const
{
    return m_private->latestQueryId.load(std::memory_order_acquire);
}

void EngineBridge::search(const QString &query)
{
    const quint64 id = m_private->latestQueryId.fetch_add(1, std::memory_order_acq_rel) + 1;
    const QByteArray utf8 = query.toUtf8();

    // Lock-free cancel. Do not hold the engine mutex across this call.
    if (findit_engine *eng = m_private->retainForCancel(this)) {
        findit_engine_cancel(eng, id - 1);
        m_private->release();
    }

    bool queued = false;
    {
        std::lock_guard lock(m_private->mu);
        if (m_engine && !m_private->stop) {
            if (!m_private->pending || m_private->pending->id < id)
                m_private->pending = PendingQuery {id, utf8};
            queued = true;
        }
    }
    if (!queued) {
        SearchBatch batch;
        batch.queryId = id;
        QMetaObject::invokeMethod(this, [this, batch] {
            if (m_private->latestQueryId.load(std::memory_order_acquire) != batch.queryId)
                return;
            emit searchCompleted(batch);
        }, Qt::QueuedConnection);
        return;
    }

    ensureWorker();
    m_private->cv.notify_one();
}

void EngineBridge::recordOpen(const QString &path)
{
    findit_engine *eng = m_private->retain(this);
    if (!eng)
        return;
    const QByteArray utf8 = path.toUtf8();
    findit_engine_record_open(eng, utf8.constData(), size_t(utf8.size()));
    m_private->release();
}

void EngineBridge::setScope(const QString &absPath)
{
    if (findit_engine *eng = m_private->retain(this)) {
        QByteArray utf8;
        const char *ptr = nullptr;
        if (!absPath.isEmpty()) {
            utf8 = absPath.toUtf8();
            ptr = utf8.constData();
        }
        findit_engine_set_scope(eng, ptr);
        m_private->release();
    }
    m_activeScope = absPath;
    emit scopeChanged();
}

void EngineBridge::setContext(const QString &absPath)
{
    findit_engine *eng = m_private->retain(this);
    if (!eng)
        return;
    QByteArray utf8;
    const char *ptr = nullptr;
    if (!absPath.isEmpty()) {
        utf8 = absPath.toUtf8();
        ptr = utf8.constData();
    }
    findit_engine_set_context(eng, ptr);
    m_private->release();
}

QVariantList EngineBridge::contentSnippets(quint32 fileId, const QString &query)
{
    findit_engine *eng = m_private->retain(this);
    if (!eng)
        return {};
    const QByteArray utf8 = query.toUtf8();
    FreedString json;
    const findit_err_t err = findit_engine_content_snippets(
        eng, fileId, utf8.isEmpty() ? nullptr : utf8.constData(), size_t(utf8.size()), json.out());
    m_private->release();
    if (err != FINDIT_OK)
        return {};
    return parseJsonArray(json.get());
}

QVariantList EngineBridge::history(quint32 fileId)
{
    findit_engine *eng = m_private->retain(this);
    if (!eng)
        return {};
    FreedString json;
    const findit_err_t err = findit_engine_history(eng, fileId, json.out());
    m_private->release();
    if (err != FINDIT_OK)
        return {};
    return parseJsonArray(json.get());
}

QVariantMap EngineBridge::repoInfo(quint32 repoId)
{
    findit_engine *eng = m_private->retain(this);
    if (!eng)
        return {};
    FreedString json;
    const findit_err_t err = findit_engine_repo_info(eng, repoId, json.out());
    m_private->release();
    if (err != FINDIT_OK)
        return {};
    return parseJsonObject(json.get());
}

QVariantList EngineBridge::volumes()
{
    findit_engine *eng = m_private->retain(this);
    if (!eng)
        return {};
    FreedString json;
    const findit_err_t err = findit_engine_volumes(eng, json.out());
    m_private->release();
    if (err != FINDIT_OK)
        return {};
    return parseJsonArray(json.get());
}

bool EngineBridge::reloadConfig(const SettingsStore &settings)
{
    findit_engine *eng = m_private->retain(this);
    if (!eng)
        return false;

    // Local buffers stay put for the call. Member pointer vectors are replaced
    // only after reload_config returns, and the previous bytes are retired.
    ConfigBuffers next = buildBuffers(m_appSupportDir, settings);
    const findit_config_t cfg = makeConfig(next, settings, m_persist);
    const findit_err_t err = findit_engine_reload_config(eng, &cfg);
    if (err == FINDIT_OK) {
        bool closing = false;
        {
            std::lock_guard lock(m_private->mu);
            closing = m_private->stop;
        }
        if (!closing)
            m_private->install(this, std::move(next));
        else
            m_private->retireLoose(std::move(next));
    } else {
        m_private->retireLoose(std::move(next));
    }
    m_private->release();
    return err == FINDIT_OK;
}

void EngineBridge::reindex()
{
    {
        std::lock_guard lock(m_private->mu);
        if (!m_engine || m_private->stop)
            return;
        m_private->reindexRequested = true;
    }
    ensureWorker();
    m_private->cv.notify_one();
}

void EngineBridge::compact()
{
    bool queued = false;
    {
        std::lock_guard lock(m_private->mu);
        if (m_engine && !m_private->stop) {
            m_private->compactRequested = true;
            queued = true;
        }
    }
    if (!queued) {
        QMetaObject::invokeMethod(this, [this] { emit compactFinished(false); }, Qt::QueuedConnection);
        return;
    }
    ensureWorker();
    m_private->cv.notify_one();
}

void EngineBridge::ensureWorker()
{
    std::lock_guard lock(m_private->mu);
    if (m_private->worker.joinable() || m_private->stop)
        return;

    m_private->worker = std::thread([this] {
        auto postBatch = [this](SearchBatch batch) {
            QMetaObject::invokeMethod(this, [this, batch] {
                if (m_private->latestQueryId.load(std::memory_order_acquire) != batch.queryId)
                    return;
                emit searchCompleted(batch);
            }, Qt::QueuedConnection);
        };
        auto postCompact = [this](bool ok) {
            QMetaObject::invokeMethod(this, [this, ok] { emit compactFinished(ok); }, Qt::QueuedConnection);
        };

        for (;;) {
            PendingQuery query;
            bool haveQuery = false;
            bool doReindex = false;
            bool doCompact = false;
            findit_engine *eng = nullptr;
            {
                std::unique_lock lock(m_private->mu);
                m_private->cv.wait(lock, [this] {
                    return m_private->stop || m_private->pending.has_value() || m_private->reindexRequested
                        || m_private->compactRequested;
                });
                if (m_private->stop)
                    return;
                eng = m_engine;
                doReindex = m_private->reindexRequested;
                doCompact = m_private->compactRequested;
                m_private->reindexRequested = false;
                m_private->compactRequested = false;
                if (m_private->pending) {
                    query = std::move(*m_private->pending);
                    m_private->pending.reset();
                    haveQuery = true;
                }
            }

            if (doReindex && eng)
                findit_engine_reindex(eng);
            if (doCompact) {
                bool stopped = false;
                {
                    std::lock_guard lock(m_private->mu);
                    stopped = m_private->stop;
                    if (!stopped)
                        eng = m_engine;
                }
                if (stopped || !eng)
                    postCompact(false);
                else
                    postCompact(findit_engine_compact(eng) == FINDIT_OK);
            }

            if (!haveQuery)
                continue;

            {
                std::lock_guard lock(m_private->mu);
                if (m_private->stop)
                    return;
                if (m_private->pending && m_private->pending->id > query.id)
                    continue;
                eng = m_engine;
            }
            if (m_private->latestQueryId.load(std::memory_order_acquire) != query.id)
                continue;
            if (!eng) {
                SearchBatch batch;
                batch.queryId = query.id;
                postBatch(std::move(batch));
                continue;
            }

            SearchCapture capture;
            capture.id = query.id;
            capture.batch.queryId = query.id;
            const char *queryPtr = query.utf8.isEmpty() ? nullptr : query.utf8.constData();
            const findit_err_t rc = findit_engine_search(
                eng, query.id, queryPtr, size_t(query.utf8.size()), &searchThunk, &capture);
            if (!capture.called) {
                capture.batch.queryId = query.id;
                capture.batch.error = int(rc);
            }
            if (capture.batch.error == FINDIT_ERR_CANCELED)
                continue;
            if (m_private->latestQueryId.load(std::memory_order_acquire) != query.id)
                continue;
            {
                std::lock_guard lock(m_private->mu);
                if (m_private->stop)
                    return;
            }
            if (capture.batch.queryId == 0)
                capture.batch.queryId = query.id;
            postBatch(std::move(capture.batch));
        }
    });
}

void EngineBridge::applyStatus()
{
    StatusUpdate update;
    {
        std::lock_guard lock(m_private->mu);
        if (!m_private->acceptStatus || !m_private->statusPending) {
            m_private->statusPending = false;
            return;
        }
        update = m_private->status;
        m_private->statusPending = false;
    }
    m_indexState = update.state;
    m_lastError = update.lastError;
    m_fileCount = update.fileCount;
    m_walkFilesSeen = update.walkFilesSeen;
    m_statusMessage = update.message;
    m_indexing = update.indexing;
    emit statusChanged();
}

void EngineBridge::noteLog(const QString &message)
{
    if (!message.contains(QStringLiteral("fs.inotify.max_user_watches")))
        return;
    if (m_watcherDegraded)
        return;
    m_watcherDegraded = true;
    emit statusChanged();
}

bool EngineBridge::storeConfig(const SettingsStore &settings)
{
    m_private->install(this, buildBuffers(m_appSupportDir, settings));
    return true;
}

void EngineBridge::stopLiveService()
{
    findit_engine *eng = nullptr;
    {
        std::lock_guard lock(m_private->mu);
        eng = m_engine;
    }
    if (!eng)
        return;
    findit_engine_live_service(eng, nullptr);
    m_liveSocketPath.clear();
}
