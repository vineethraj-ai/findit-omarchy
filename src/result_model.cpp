#include "result_model.h"

#include "findit.h"

#include <QDateTime>
#include <QLocale>
#include <QVariantList>
#include <QVariantMap>

#include <algorithm>
#include <limits>

namespace {

bool isUtf8Continuation(unsigned char byte)
{
    return (byte & 0xC0) == 0x80;
}

// Move an index onto a codepoint boundary. `start` walks backward off a
// continuation byte; `end` (exclusive) walks forward so a span never splits
// a codepoint.
int snapStart(const QByteArray &utf8, int index)
{
    const int n = utf8.size();
    if (index < 0)
        index = 0;
    if (index > n)
        index = n;
    while (index > 0 && index < n && isUtf8Continuation(static_cast<unsigned char>(utf8.at(index))))
        --index;
    return index;
}

int snapEnd(const QByteArray &utf8, int index)
{
    const int n = utf8.size();
    if (index < 0)
        index = 0;
    if (index > n)
        index = n;
    while (index < n && isUtf8Continuation(static_cast<unsigned char>(utf8.at(index))))
        ++index;
    return index;
}

} // namespace

ResultModel::ResultModel(QObject *parent)
    : QAbstractListModel(parent)
{
}

int ResultModel::rowCount(const QModelIndex &parent) const
{
    if (parent.isValid())
        return 0;
    return m_hits.size();
}

QVariant ResultModel::data(const QModelIndex &index, int role) const
{
    if (!index.isValid() || index.column() != 0 || index.row() < 0 || index.row() >= m_hits.size())
        return {};

    const SearchHit &hit = m_hits.at(index.row());
    switch (role) {
    case FileIdRole:
        return hit.fileId;
    case PathRole:
        return hit.path;
    case BasenameRole:
        return hit.basename;
    case ParentDirRole:
        return hit.parentDir;
    case ScoreRole:
        return hit.score;
    case SizeRole:
        return QVariant::fromValue(hit.size);
    case FormattedSizeRole:
        return index.row() < m_sizes.size() ? QVariant(m_sizes.at(index.row()))
                                            : QVariant(formatSize(hit.size));
    case MtimeMsRole:
        return hit.mtimeNs / 1000000;
    case FormattedDateRole:
        return index.row() < m_dates.size() ? QVariant(m_dates.at(index.row()))
                                            : QVariant(formatDate(hit.mtimeNs));
    case KindRole:
        return hit.kind;
    case FileFlagsRole:
        return hit.fileFlags;
    case HitFlagsRole:
        return hit.hitFlags;
    case RepoIdRole:
        return hit.repoId;
    case BasenameRunsRole:
        return runsFor(hit.basename, hit.spans, 0);
    case ParentRunsRole:
        return runsFor(hit.parentDir, hit.spans, 1);
    case IsDeletedRole:
        return (hit.hitFlags & FINDIT_HIT_DELETED) != 0;
    case IsRenamedRole:
        return (hit.hitFlags & FINDIT_HIT_RENAMED) != 0;
    case IsContentMatchRole:
        return (hit.hitFlags & FINDIT_HIT_CONTENT) != 0;
    case IsRepoActiveRole:
        return (hit.hitFlags & FINDIT_HIT_REPO_ACTIVE) != 0;
    case IsOfflineRole:
        return (hit.fileFlags & FINDIT_FLAG_OFFLINE) != 0;
    case KindIconRole:
        switch (hit.kind) {
        case FINDIT_KIND_DIR:
            return QStringLiteral("folder");
        case FINDIT_KIND_SYMLINK:
            return QStringLiteral("symlink");
        case FINDIT_KIND_PACKAGE:
            return QStringLiteral("package");
        default:
            return QStringLiteral("file");
        }
    default:
        return {};
    }
}

QHash<int, QByteArray> ResultModel::roleNames() const
{
    return {
        {FileIdRole, "fileId"},
        {PathRole, "path"},
        {BasenameRole, "basename"},
        {ParentDirRole, "parentDir"},
        {ScoreRole, "score"},
        {SizeRole, "size"},
        {FormattedSizeRole, "formattedSize"},
        {MtimeMsRole, "mtimeMs"},
        {FormattedDateRole, "formattedDate"},
        {KindRole, "kind"},
        {FileFlagsRole, "fileFlags"},
        {HitFlagsRole, "hitFlags"},
        {RepoIdRole, "repoId"},
        {BasenameRunsRole, "basenameRuns"},
        {ParentRunsRole, "parentRuns"},
        {IsDeletedRole, "isDeleted"},
        {IsRenamedRole, "isRenamed"},
        {IsContentMatchRole, "isContentMatch"},
        {IsRepoActiveRole, "isRepoActive"},
        {IsOfflineRole, "isOffline"},
        {KindIconRole, "kindIcon"},
    };
}

SearchHit ResultModel::hitAt(int row) const
{
    if (row < 0 || row >= m_hits.size())
        return {};
    return m_hits.at(row);
}

void ResultModel::setBatch(const SearchBatch &batch)
{
    const int previous = m_hits.size();
    beginResetModel();
    m_hits = batch.hits;
    m_sizes.resize(m_hits.size());
    m_dates.resize(m_hits.size());
    for (int i = 0; i < m_hits.size(); ++i) {
        m_sizes[i] = formatSize(m_hits.at(i).size);
        m_dates[i] = formatDate(m_hits.at(i).mtimeNs);
    }
    endResetModel();
    if (previous != m_hits.size())
        emit countChanged();
}

void ResultModel::reformat()
{
    if (m_hits.isEmpty())
        return;
    for (int i = 0; i < m_hits.size(); ++i) {
        m_sizes[i] = formatSize(m_hits.at(i).size);
        m_dates[i] = formatDate(m_hits.at(i).mtimeNs);
    }
    emit dataChanged(index(0, 0), index(m_hits.size() - 1, 0),
                     {FormattedSizeRole, FormattedDateRole});
}

QVariantList ResultModel::runsFor(const QString &text, const QVector<SearchSpan> &spans, quint16 field)
{
    const QByteArray utf8 = text.toUtf8();
    const int n = utf8.size();

    struct Range {
        int start = 0;
        int end = 0;
    };
    QVector<Range> ranges;
    ranges.reserve(spans.size());
    for (const SearchSpan &span : spans) {
        if (span.field != field || span.len == 0)
            continue;
        int start = int(span.start);
        if (start < 0 || start >= n)
            continue;
        int end = start + int(span.len);
        if (end < start)
            continue;
        if (end > n)
            end = n;
        start = snapStart(utf8, start);
        end = snapEnd(utf8, end);
        if (start < 0 || start >= end || start >= n)
            continue;
        if (end > n)
            end = n;
        ranges.push_back(Range{start, end});
    }

    std::sort(ranges.begin(), ranges.end(), [](const Range &a, const Range &b) {
        return a.start < b.start || (a.start == b.start && a.end < b.end);
    });

    QVector<Range> merged;
    merged.reserve(ranges.size());
    for (const Range &range : ranges) {
        if (!merged.isEmpty() && range.start <= merged.last().end)
            merged.last().end = std::max(merged.last().end, range.end);
        else
            merged.push_back(range);
    }

    QVariantList runs;
    auto append = [&](int from, int to, bool matched) {
        if (from >= to)
            return;
        const QString piece = QString::fromUtf8(utf8.constData() + from, to - from);
        if (!runs.isEmpty()) {
            QVariantMap previous = runs.last().toMap();
            if (previous.value(QStringLiteral("matched")).toBool() == matched) {
                previous.insert(QStringLiteral("text"),
                                previous.value(QStringLiteral("text")).toString() + piece);
                runs.last() = previous;
                return;
            }
        }
        QVariantMap run;
        run.insert(QStringLiteral("text"), piece);
        run.insert(QStringLiteral("matched"), matched);
        runs.push_back(run);
    };

    int cursor = 0;
    for (const Range &range : merged) {
        if (range.start > cursor)
            append(cursor, range.start, false);
        const int from = std::max(range.start, cursor);
        if (range.end > from)
            append(from, range.end, true);
        cursor = std::max(cursor, range.end);
    }
    if (cursor < n)
        append(cursor, n, false);
    return runs;
}

QString ResultModel::formatSize(quint64 bytes) const
{
    const qint64 capped = bytes > quint64(std::numeric_limits<qint64>::max())
        ? std::numeric_limits<qint64>::max()
        : qint64(bytes);
    return QLocale().formattedDataSize(capped);
}

QString ResultModel::formatDate(qint64 mtimeNs) const
{
    if (mtimeNs == 0)
        return {};
    const qint64 mtimeMs = mtimeNs / 1000000;
    return QLocale().toString(QDateTime::fromMSecsSinceEpoch(mtimeMs), QLocale::ShortFormat);
}
