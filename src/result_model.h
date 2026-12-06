#pragma once

#include "engine_bridge.h"

#include <QAbstractListModel>

// Search hits for the results ListView. BasenameRunsRole and ParentRunsRole
// are QVariantList of { "text": QString, "matched": bool }. Spans are clamped
// to UTF-8 codepoint boundaries. Filenames are never turned into HTML.
//
// Role names (QML model properties): fileId, path, basename, parentDir, score,
// size, formattedSize, mtimeMs, formattedDate, kind, fileFlags, hitFlags,
// repoId, basenameRuns, parentRuns, isDeleted, isRenamed, isContentMatch,
// isRepoActive, isOffline, kindIcon.
// kindIcon is "folder", "symlink", "package", or "file".
class ResultModel : public QAbstractListModel {
    Q_OBJECT
    Q_PROPERTY(int count READ count NOTIFY countChanged)

public:
    enum Role {
        FileIdRole = Qt::UserRole + 1,
        PathRole,
        BasenameRole,
        ParentDirRole,
        ScoreRole,
        SizeRole,
        FormattedSizeRole,
        MtimeMsRole,
        FormattedDateRole,
        KindRole,
        FileFlagsRole,
        HitFlagsRole,
        RepoIdRole,
        BasenameRunsRole,
        ParentRunsRole,
        IsDeletedRole,
        IsRenamedRole,
        IsContentMatchRole,
        IsRepoActiveRole,
        IsOfflineRole,
        KindIconRole
    };
    Q_ENUM(Role)

    explicit ResultModel(QObject *parent = nullptr);

    int rowCount(const QModelIndex &parent = QModelIndex()) const override;
    QVariant data(const QModelIndex &index, int role) const override;
    QHash<int, QByteArray> roleNames() const override;

    int count() const { return m_hits.size(); }
    SearchHit hitAt(int row) const;
    void setBatch(const SearchBatch &batch);
    // Rebuild formatted size and date after a language change.
    void reformat();

signals:
    void countChanged();

private:
    static QVariantList runsFor(const QString &text, const QVector<SearchSpan> &spans, quint16 field);
    QString formatSize(quint64 bytes) const;
    QString formatDate(qint64 mtimeNs) const;

    QVector<SearchHit> m_hits;
    QVector<QString> m_sizes;
    QVector<QString> m_dates;
};
