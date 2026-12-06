#include "backend.h"

#include "findit.h"

#include <QDateTime>
#include <QLocale>

#include <algorithm>
#include <limits>

namespace {

QString formatSize(quint64 bytes)
{
    const qint64 capped = bytes > quint64(std::numeric_limits<qint64>::max())
        ? std::numeric_limits<qint64>::max()
        : qint64(bytes);
    return QLocale().formattedDataSize(capped);
}

QString formatDate(qint64 mtimeNs)
{
    if (mtimeNs == 0)
        return {};
    const qint64 mtimeMs = mtimeNs / 1000000;
    return QLocale().toString(QDateTime::fromMSecsSinceEpoch(mtimeMs), QLocale::ShortFormat);
}

QString kindLabel(quint32 kind)
{
    switch (kind) {
    case FINDIT_KIND_DIR:
        return QStringLiteral("folder");
    case FINDIT_KIND_SYMLINK:
        return QStringLiteral("symlink");
    case FINDIT_KIND_PACKAGE:
        return QStringLiteral("package");
    case FINDIT_KIND_FILE:
    default:
        return QStringLiteral("file");
    }
}

} // namespace

Backend::Backend(QObject *parent)
    : Backend(QString(), SettingsStore::defaultAppSupportPath(), true, parent)
{
}

Backend::Backend(const QString &settingsPath, const QString &appSupportDir, bool persist, QObject *parent)
    : QObject(parent)
    , m_settings(new SettingsStore(settingsPath, this))
    , m_engine(new EngineBridge(this))
    , m_results(new ResultModel(this))
    , m_preview(new PreviewProvider(this))
    , m_actions(new FileActions(this))
{
    wire();
    m_preview->setEngine(m_engine);
    m_actions->setEngine(m_engine);
    // A failed open leaves engineError set. Search still runs and stays empty.
    m_engine->open(*m_settings, appSupportDir, persist);
    // Remember where the engine starts so a walk that finishes before our
    // statusChanged slot runs is still noticed below.
    m_wasIndexing = m_engine->indexing();
    m_lastFileCount = m_engine->fileCount();
    m_engine->search(m_query);
}

Backend::~Backend() = default;

QString Backend::activeScope() const
{
    return m_engine->activeScope();
}

bool Backend::indexing() const
{
    return m_engine->indexing();
}

bool Backend::watcherDegraded() const
{
    return m_engine->watcherDegraded();
}

quint32 Backend::fileCount() const
{
    return m_engine->fileCount();
}

quint64 Backend::walkFilesSeen() const
{
    return m_engine->walkFilesSeen();
}

QString Backend::statusMessage() const
{
    return m_engine->statusMessage();
}

QString Backend::engineError() const
{
    return m_engine->engineError();
}

QString Backend::liveSocketPath() const
{
    return m_engine->liveSocketPath();
}

bool Backend::residentMode() const
{
    return m_settings->residentMode();
}

QString Backend::windowMode() const
{
    return m_settings->windowMode();
}

bool Backend::previewDirty() const
{
    return m_preview->dirty();
}

QString Backend::toast() const
{
    return m_toast;
}

void Backend::setQuery(const QString &text)
{
    m_query = text;
    emit queryChanged();
    m_engine->search(text);
}

void Backend::moveSelection(int delta)
{
    if (m_results->count() <= 0) {
        selectRow(-1);
        return;
    }
    int base = m_selectedRow;
    if (base < 0)
        base = delta < 0 ? m_results->count() - 1 : 0;
    selectRow(base + delta);
}

void Backend::pageSelection(int pages)
{
    moveSelection(pages * 10);
}

void Backend::selectRow(int row)
{
    const int count = m_results->count();
    if (count <= 0)
        row = -1;
    else if (row < 0)
        row = 0;
    else if (row >= count)
        row = count - 1;
    if (m_selectedRow != row) {
        m_selectedRow = row;
        emit stateChanged();
    }
    loadPreviewForRow(row);
}

void Backend::openSelected()
{
    const SearchHit hit = selectedHit();
    if (hit.path.isEmpty())
        return;
    m_actions->openFile(hit.path);
    if (residentMode())
        emit requestHide();
}

void Backend::openSelectedInEditor()
{
    const SearchHit hit = selectedHit();
    if (!hit.path.isEmpty())
        m_actions->openInEditor(hit.path);
}

void Backend::revealSelected()
{
    const SearchHit hit = selectedHit();
    if (!hit.path.isEmpty())
        m_actions->revealInFileManager(hit.path);
}

void Backend::copySelectedPath()
{
    const SearchHit hit = selectedHit();
    if (!hit.path.isEmpty())
        m_actions->copyPath(hit.path);
}

void Backend::trashSelected()
{
    const SearchHit hit = selectedHit();
    if (!hit.path.isEmpty())
        m_actions->moveToTrash(hit.path);
}

void Backend::undoTrash()
{
    m_actions->undoTrash();
}

void Backend::togglePreviewEdit()
{
    if (m_preview->editing())
        m_preview->cancelEdit();
    else
        m_preview->beginEdit();
}

bool Backend::savePreview()
{
    return m_preview->save();
}

void Backend::clearQuery()
{
    setQuery(QString());
}

void Backend::clearScope()
{
    m_engine->setScope(QString());
}

void Backend::reindex()
{
    m_engine->reindex();
}

void Backend::compact()
{
    m_engine->compact();
}

void Backend::applySettings()
{
    m_engine->reloadConfig(*m_settings);
}

void Backend::pickRoot()
{
    m_pickTarget = PickTarget::Root;
    m_actions->pickDirectory();
}

void Backend::pickExcludePath()
{
    m_pickTarget = PickTarget::ExcludePath;
    m_actions->pickDirectory();
}

QVariantMap Backend::whyRanked(int row)
{
    if (row < 0 || row >= m_results->count())
        return {};
    const SearchHit hit = m_results->hitAt(row);
    QVariantMap map;
    map.insert(QStringLiteral("path"), hit.path);
    map.insert(QStringLiteral("basename"), hit.basename);
    map.insert(QStringLiteral("parentDir"), hit.parentDir);
    map.insert(QStringLiteral("score"), hit.score);
    map.insert(QStringLiteral("kind"), kindLabel(hit.kind));
    const QString sizeText = formatSize(hit.size);
    const QString modified = formatDate(hit.mtimeNs);
    map.insert(QStringLiteral("size"), sizeText);
    map.insert(QStringLiteral("sizeBytes"), QVariant::fromValue(static_cast<qulonglong>(hit.size)));
    map.insert(QStringLiteral("formattedSize"), sizeText);
    map.insert(QStringLiteral("mtimeMs"), hit.mtimeNs / 1000000);
    map.insert(QStringLiteral("modified"), modified);
    map.insert(QStringLiteral("formattedDate"), modified);
    map.insert(QStringLiteral("hitFlags"), hit.hitFlags);
    map.insert(QStringLiteral("fileFlags"), hit.fileFlags);
    map.insert(QStringLiteral("fileId"), hit.fileId);
    map.insert(QStringLiteral("repo"), m_engine->repoInfo(hit.repoId));
    map.insert(QStringLiteral("history"), QVariant::fromValue(m_engine->history(hit.fileId)));
    return map;
}

QVariantList Backend::historyForRow(int row)
{
    if (row < 0 || row >= m_results->count())
        return {};
    return m_engine->history(m_results->hitAt(row).fileId);
}

void Backend::nextPdfPage()
{
    m_preview->nextPdfPage();
}

void Backend::prevPdfPage()
{
    m_preview->prevPdfPage();
}

void Backend::nextSnippet()
{
    m_preview->nextSnippet();
}

void Backend::prevSnippet()
{
    m_preview->prevSnippet();
}

void Backend::resolveDiscard(const QString &choice)
{
    if (choice == QLatin1String("save")) {
        if (!savePreview()) {
            const QString message = m_preview->error();
            if (!message.isEmpty())
                setToast(message);
            return;
        }
        finishPending();
        return;
    }
    if (choice == QLatin1String("discard")) {
        m_preview->cancelEdit();
        finishPending();
        return;
    }
    if (!m_pendingAction.isEmpty()) {
        m_pendingAction.clear();
        emit stateChanged();
    }
}

void Backend::requestClose(const QString &action)
{
    if (previewDirty()) {
        m_pendingAction = action;
        emit stateChanged();
        emit askDiscard();
        return;
    }
    m_pendingAction = action;
    finishPending();
}

void Backend::showQuery(const QString &text)
{
    setQuery(text);
    emit requestFocusSearch();
}

void Backend::focusSearch()
{
    emit requestFocusSearch();
}

void Backend::wire()
{
    connect(m_engine, &EngineBridge::searchCompleted, this, [this](const SearchBatch &batch) {
        if (batch.queryId != m_engine->latestQueryId())
            return;
        if (batch.queryId != 0 && batch.queryId == m_seenQueryId)
            return;
        m_seenQueryId = batch.queryId;
        m_results->setBatch(batch);
        const qsizetype hits = batch.hits.size();
        m_hitCount = hits > qsizetype(std::numeric_limits<int>::max()) ? std::numeric_limits<int>::max()
                                                                      : static_cast<int>(hits);
        m_elapsedMs = static_cast<double>(batch.elapsedNs) / 1e6;
        m_filterErrorOffset = batch.filterError > static_cast<quint32>(std::numeric_limits<int>::max())
            ? std::numeric_limits<int>::max()
            : static_cast<int>(batch.filterError);
        m_selectedRow = m_hitCount > 0 ? 0 : -1;
        emit stateChanged();
        loadPreviewForRow(m_selectedRow);
    });
    connect(m_engine, &EngineBridge::statusChanged, this, [this] {
        const bool indexing = m_engine->indexing();
        const quint32 count = m_engine->fileCount();
        // The first search can run before the walk publishes any files. Rerun
        // it when a walk we saw running finishes, and also when the engine was
        // never seen indexing but has just published its first files (a fast
        // walk can finish before this slot sees indexing == true).
        const bool finishedWalk = m_wasIndexing && !indexing;
        const bool firstFilesReady = !indexing && count > 0 && m_lastFileCount == 0 && m_hitCount == 0;
        if (finishedWalk || firstFilesReady)
            m_engine->search(m_query);
        m_wasIndexing = indexing;
        m_lastFileCount = count;
        emit stateChanged();
    });
    connect(m_engine, &EngineBridge::scopeChanged, this, &Backend::stateChanged);
    connect(m_settings, &SettingsStore::changed, this, &Backend::stateChanged);
    connect(m_preview, &PreviewProvider::changed, this, &Backend::stateChanged);
    connect(m_actions, &FileActions::toastMessage, this, [this](const QString &message) { setToast(message); });
    connect(m_actions, &FileActions::directoryPicked, this, [this](const QString &path) {
        if (m_pickTarget == PickTarget::ExcludePath)
            m_settings->addExcludePath(path);
        else
            m_settings->addRoot(path);
    });
    connect(m_actions, &FileActions::pickFailed, this, [this](const QString &error) { setToast(error); });
}

void Backend::loadPreviewForRow(int row)
{
    if (row < 0 || row >= m_results->count()) {
        m_preview->clear();
        return;
    }
    const SearchHit hit = m_results->hitAt(row);
    m_preview->load(hit.path, hit.fileId, hit.hitFlags, hit.fileFlags);
}

SearchHit Backend::selectedHit() const
{
    return m_results->hitAt(m_selectedRow);
}

void Backend::setToast(const QString &message)
{
    if (m_toast == message)
        return;
    m_toast = message;
    emit toastChanged();
    emit stateChanged();
}

void Backend::finishPending()
{
    const QString action = m_pendingAction;
    if (!m_pendingAction.isEmpty()) {
        m_pendingAction.clear();
        emit stateChanged();
    }
    if (action == QLatin1String("hide"))
        emit requestHide();
    else if (action == QLatin1String("quit"))
        emit requestQuit();
    else if (action == QLatin1String("clear"))
        clearQuery();
}
