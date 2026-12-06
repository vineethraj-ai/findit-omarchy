#include "preview_provider.h"

#include "engine_bridge.h"

#include <poppler-qt6.h>

#include <QDir>
#include <QFile>
#include <QFileInfo>
#include <QFutureWatcher>
#include <QImageReader>
#include <QMutex>
#include <QMutexLocker>
#include <QQmlEngine>
#include <QQuickImageProvider>
#include <QRegularExpression>
#include <QSaveFile>
#include <QSyntaxHighlighter>
#include <QTextDocument>
#include <QtConcurrent>

#include <algorithm>
#include <cmath>
#include <exception>
#include <memory>

namespace {

constexpr qint64 kMaxTextBytes = 512 * 1024;
constexpr int kMaxDirectoryEntries = 500;
constexpr int kMaxImageSide = 1600;
constexpr int kMaxPdfWidth = 1440;
constexpr int kMaxHighlightChars = 4000;

// Images the provider may serve. requestImage runs off the GUI thread.
struct PreviewCache {
    QMutex mutex;
    quint64 acceptedGeneration = 0;
    QHash<QString, QImage> images;
};

class FinditImageProvider : public QQuickImageProvider
{
public:
    explicit FinditImageProvider(const std::shared_ptr<PreviewCache> &cache)
        : QQuickImageProvider(QQuickImageProvider::Image)
        , m_cache(cache)
    {
    }

    void detach()
    {
        std::shared_ptr<PreviewCache> cache;
        {
            QMutexLocker lock(&m_mutex);
            cache = std::move(m_cache);
        }
        if (!cache)
            return;
        QMutexLocker dataLock(&cache->mutex);
        cache->images.clear();
        cache->acceptedGeneration = 0;
    }

    QImage requestImage(const QString &id, QSize *size, const QSize &requestedSize) override
    {
        std::shared_ptr<PreviewCache> cache;
        {
            QMutexLocker lock(&m_mutex);
            cache = m_cache;
        }
        if (!cache)
            return {};

        QString key = id;
        const int hash = key.indexOf(QLatin1Char('#'));
        if (hash >= 0)
            key.truncate(hash);
        const int query = key.indexOf(QLatin1Char('?'));
        if (query >= 0)
            key.truncate(query);
        if (key.startsWith(QLatin1Char('/')))
            key.remove(0, 1);

        QMutexLocker dataLock(&cache->mutex);
        const QStringList parts = key.split(QLatin1Char('/'));
        bool ok = false;
        const quint64 generation = parts.size() >= 2 ? parts.at(1).toULongLong(&ok) : 0;
        if (!ok || generation == 0 || generation != cache->acceptedGeneration) {
            if (size)
                *size = QSize();
            return {};
        }
        const QImage image = cache->images.value(key);
        if (size)
            *size = image.size();
        if (image.isNull())
            return {};
        if (requestedSize.isValid() && requestedSize.width() > 0 && requestedSize.height() > 0
            && requestedSize != image.size()) {
            return image.scaled(requestedSize, Qt::KeepAspectRatio, Qt::SmoothTransformation);
        }
        return image;
    }

private:
    QMutex m_mutex;
    std::shared_ptr<PreviewCache> m_cache;
};

// Poppler document moved from the worker to the GUI thread. The worker never
// touches PreviewProvider; a newer load bumps generation under the mutex.
struct PdfSlot {
    QMutex mutex;
    quint64 generation = 0;
    std::unique_ptr<Poppler::Document> document;
};

QString formatSize(qint64 bytes)
{
    if (bytes < 0)
        bytes = 0;
    if (bytes < 1024)
        return QString::number(bytes) + QStringLiteral(" B");
    static const char *units[] = {"KB", "MB", "GB", "TB", "PB"};
    double value = double(bytes);
    int unit = -1;
    do {
        value /= 1024.0;
        ++unit;
    } while (value >= 1024.0 && unit < 4);
    return QString::number(value, 'f', 1) + QLatin1Char(' ') + QLatin1String(units[unit]);
}

QString formatMtime(const QDateTime &time)
{
    if (!time.isValid())
        return {};
    return time.toString(QStringLiteral("yyyy-MM-dd HH:mm"));
}

QString formatPermissions(QFile::Permissions permissions)
{
    QString text(9, QLatin1Char('-'));
    const QFile::Permission bits[9] = {
        QFile::ReadOwner, QFile::WriteOwner, QFile::ExeOwner,
        QFile::ReadGroup, QFile::WriteGroup, QFile::ExeGroup,
        QFile::ReadOther, QFile::WriteOther, QFile::ExeOther};
    const QChar symbols[3] = {QLatin1Char('r'), QLatin1Char('w'), QLatin1Char('x')};
    for (int i = 0; i < 9; ++i) {
        if (permissions & bits[i])
            text[i] = symbols[i % 3];
    }
    return text;
}

bool isImageSuffix(const QString &suffix)
{
    return suffix == QLatin1String("png") || suffix == QLatin1String("jpg") || suffix == QLatin1String("jpeg")
        || suffix == QLatin1String("webp") || suffix == QLatin1String("gif") || suffix == QLatin1String("bmp")
        || suffix == QLatin1String("svg") || suffix == QLatin1String("ico") || suffix == QLatin1String("avif");
}

bool isMarkdownSuffix(const QString &suffix)
{
    return suffix == QLatin1String("md") || suffix == QLatin1String("markdown") || suffix == QLatin1String("mdown");
}

bool isCodeSuffix(const QString &suffix)
{
    return suffix == QLatin1String("rs") || suffix == QLatin1String("c") || suffix == QLatin1String("h")
        || suffix == QLatin1String("cpp") || suffix == QLatin1String("hpp") || suffix == QLatin1String("qml")
        || suffix == QLatin1String("py") || suffix == QLatin1String("js") || suffix == QLatin1String("ts")
        || suffix == QLatin1String("tsx") || suffix == QLatin1String("jsx") || suffix == QLatin1String("go")
        || suffix == QLatin1String("sh") || suffix == QLatin1String("bash") || suffix == QLatin1String("zsh")
        || suffix == QLatin1String("lua") || suffix == QLatin1String("json") || suffix == QLatin1String("toml")
        || suffix == QLatin1String("yaml") || suffix == QLatin1String("yml") || suffix == QLatin1String("sql")
        || suffix == QLatin1String("css") || suffix == QLatin1String("html") || suffix == QLatin1String("xml")
        || suffix == QLatin1String("cmake");
}

bool isSpecialCodeName(const QString &baseName)
{
    return baseName == QLatin1String("CMakeLists.txt") || baseName == QLatin1String("PKGBUILD")
        || baseName == QLatin1String("Makefile") || baseName == QLatin1String("Dockerfile");
}

bool isTextSuffix(const QString &suffix)
{
    return suffix == QLatin1String("txt") || suffix == QLatin1String("log") || suffix == QLatin1String("ini")
        || suffix == QLatin1String("conf") || suffix == QLatin1String("cfg") || suffix == QLatin1String("csv")
        || suffix == QLatin1String("env") || suffix == QLatin1String("gitignore")
        || suffix == QLatin1String("finditignore");
}

bool isVideoSuffix(const QString &suffix)
{
    return suffix == QLatin1String("mp4") || suffix == QLatin1String("mkv") || suffix == QLatin1String("webm")
        || suffix == QLatin1String("mov");
}

bool isAudioSuffix(const QString &suffix)
{
    return suffix == QLatin1String("mp3") || suffix == QLatin1String("flac") || suffix == QLatin1String("ogg")
        || suffix == QLatin1String("wav") || suffix == QLatin1String("m4a") || suffix == QLatin1String("opus");
}

bool isRealLocalWritable(const QFileInfo &info, quint32 fileFlags)
{
    // Dataless, unreadable, or offline volumes are not a real local file.
    constexpr quint32 blocked = (1u << 1) | (1u << 2) | (1u << 4);
    return info.exists() && info.isFile() && !info.isSymLink() && info.isWritable()
        && (fileFlags & blocked) == 0;
}

struct TextRead {
    bool ok = false;
    bool hasNul = false;
    bool truncated = false;
    QString text;
    QString error;
};

TextRead readTextFile(const QString &path, qint64 fileSize)
{
    TextRead read;
    QFile file(path);
    if (!file.open(QIODevice::ReadOnly)) {
        read.error = file.errorString();
        return read;
    }
    const qint64 size = fileSize >= 0 ? fileSize : file.size();
    read.truncated = size > kMaxTextBytes;
    const QByteArray bytes = file.read(kMaxTextBytes);
    if (bytes.isEmpty() && file.error() != QFile::NoError) {
        read.error = file.errorString();
        return read;
    }
    read.ok = true;
    read.hasNul = bytes.contains('\0');
    read.text = QString::fromUtf8(bytes);
    return read;
}

QImage scaleLongerSide(QImage image, int maxSide)
{
    if (image.isNull() || maxSide <= 0)
        return image;
    const int width = image.width();
    const int height = image.height();
    const int longer = std::max(width, height);
    if (longer <= maxSide || width <= 0 || height <= 0)
        return image;
    int targetWidth = 0;
    int targetHeight = 0;
    if (width >= height) {
        targetWidth = maxSide;
        targetHeight = std::max(1, int((qint64(height) * maxSide) / width));
    } else {
        targetHeight = maxSide;
        targetWidth = std::max(1, int((qint64(width) * maxSide) / height));
    }
    return image.scaled(targetWidth, targetHeight, Qt::IgnoreAspectRatio, Qt::SmoothTransformation);
}

QImage readPreviewImage(const QString &path, QString *error)
{
    QImageReader reader(path);
    reader.setAutoTransform(true);
    const QSize rawSize = reader.size();
    if (rawSize.isValid() && rawSize.width() > 0 && rawSize.height() > 0) {
        const auto transform = reader.transformation();
        const bool quarterTurn = transform.testFlag(QImageIOHandler::TransformationRotate90);
        int width = rawSize.width();
        int height = rawSize.height();
        if (quarterTurn)
            std::swap(width, height);
        const int longer = std::max(width, height);
        if (longer > kMaxImageSide) {
            const double scale = double(kMaxImageSide) / double(longer);
            int scaledWidth = std::max(1, int(std::lround(width * scale)));
            int scaledHeight = std::max(1, int(std::lround(height * scale)));
            if (quarterTurn)
                reader.setScaledSize(QSize(scaledHeight, scaledWidth));
            else
                reader.setScaledSize(QSize(scaledWidth, scaledHeight));
        }
    }
    QImage image = reader.read();
    if (image.isNull()) {
        if (error)
            *error = reader.errorString();
        return {};
    }
    return scaleLongerSide(std::move(image), kMaxImageSide);
}

QImage renderPdfPage(Poppler::Page *page)
{
    if (!page)
        return {};
    const QSizeF points = page->pageSizeF();
    if (points.width() <= 0.0 || points.height() <= 0.0)
        return {};
    const double xres = 72.0 * (double(kMaxPdfWidth) / points.width());
    QImage image = page->renderToImage(xres, xres);
    if (image.isNull())
        return {};
    if (image.width() > kMaxPdfWidth)
        image = image.scaledToWidth(kMaxPdfWidth, Qt::SmoothTransformation);
    return image;
}

void configurePdfDocument(Poppler::Document *document)
{
    if (!document)
        return;
    document->setRenderHint(Poppler::Document::Antialiasing, true);
    document->setRenderHint(Poppler::Document::TextAntialiasing, true);
}

QString stripRemoteImages(QString text)
{
    // Qt's markdown loader fetches http(s) images. Leave local images alone.
    static const QRegularExpression markdown(
        QStringLiteral("!\\[([^\\]]*)\\]\\(\\s*https?://[^)]*\\)"),
        QRegularExpression::CaseInsensitiveOption);
    text.replace(markdown, QStringLiteral("[\\1]"));
    static const QRegularExpression html(
        QStringLiteral("<img\\b[^>]*\\bsrc\\s*=\\s*[\"']\\s*https?://[^\"']*[\"'][^>]*>"),
        QRegularExpression::CaseInsensitiveOption);
    text.replace(html, QStringLiteral("[image]"));
    return text;
}

struct WorkerResult {
    QString kind;
    QString error;
    bool truncated = false;
    bool editable = false;
    QString text;
    QString syntax;
    QString sizeText;
    QString mtimeText;
    QString permissions;
    QString symlinkTarget;
    QString mediaKind;
    QString imageKey;
    QString imageSource;
    QImage image;
    int imageWidth = 0;
    int imageHeight = 0;
    int pdfPageCount = 0;
    int pdfPage = 0;
    QVariantList directoryEntries;
    int directoryCount = 0;
    bool directoryTruncated = false;
};

void fillFileStats(const QFileInfo &info, WorkerResult *result)
{
    result->sizeText = formatSize(info.exists() ? info.size() : 0);
    result->mtimeText = formatMtime(info.lastModified());
    result->permissions = formatPermissions(info.permissions());
    if (info.isSymLink())
        result->symlinkTarget = info.symLinkTarget();
}

void fillDirectory(const QFileInfo &info, WorkerResult *result)
{
    QDir dir(info.absoluteFilePath());
    if (!info.isReadable()) {
        result->error = QStringLiteral("Cannot read directory");
        return;
    }
    QFileInfoList infos = dir.entryInfoList(QDir::AllEntries | QDir::Hidden | QDir::System | QDir::NoDotAndDotDot,
                                             QDir::Unsorted);
    std::sort(infos.begin(), infos.end(), [](const QFileInfo &a, const QFileInfo &b) {
        const bool aDir = a.isDir();
        const bool bDir = b.isDir();
        if (aDir != bDir)
            return aDir && !bDir;
        return a.fileName().compare(b.fileName(), Qt::CaseInsensitive) < 0;
    });
    result->directoryCount = int(infos.size());
    result->directoryTruncated = infos.size() > kMaxDirectoryEntries;
    const int shown = int(std::min<qsizetype>(infos.size(), kMaxDirectoryEntries));
    result->directoryEntries.reserve(shown);
    for (int i = 0; i < shown; ++i) {
        const QFileInfo &entry = infos.at(i);
        QVariantMap map;
        map.insert(QStringLiteral("name"), entry.fileName());
        map.insert(QStringLiteral("isDir"), entry.isDir());
        map.insert(QStringLiteral("sizeText"), formatSize(entry.size()));
        map.insert(QStringLiteral("mtimeText"), formatMtime(entry.lastModified()));
        result->directoryEntries.append(map);
    }
}

void finishText(WorkerResult *result, const QFileInfo &info, quint32 fileFlags, const QString &kind,
                 const TextRead &read, const QString &syntax, bool nulMeansBinary)
{
    if (!read.ok) {
        result->kind = kind;
        result->error = read.error.isEmpty() ? QStringLiteral("Could not read file") : read.error;
        return;
    }
    if (read.hasNul && nulMeansBinary) {
        result->kind = QStringLiteral("binary");
        return;
    }
    result->kind = kind;
    result->text = read.text;
    result->truncated = read.truncated;
    result->syntax = syntax;
    result->editable = !read.truncated && isRealLocalWritable(info, fileFlags);
}

WorkerResult buildPreview(const QString &path, quint32 fileFlags, quint64 generation,
                          const std::shared_ptr<PdfSlot> &pdfSlot)
{
    WorkerResult result;
    const QFileInfo info(path);
    fillFileStats(info, &result);
    if (!info.exists()) {
        result.kind = QStringLiteral("unavailable");
        result.error = QStringLiteral("File not found");
        if (!info.isSymLink())
            result.mtimeText.clear();
        return result;
    }
    if (info.isDir()) {
        result.kind = QStringLiteral("directory");
        fillDirectory(info, &result);
        return result;
    }

    const QString suffixRaw = info.suffix();
    const QString suffix = suffixRaw.toLower();
    const QString baseName = info.fileName();

    if (suffix == QLatin1String("pdf")) {
        result.kind = QStringLiteral("pdf");
        std::unique_ptr<Poppler::Document> document = Poppler::Document::load(path);
        if (!document) {
            result.error = QStringLiteral("Could not open PDF");
            return result;
        }
        configurePdfDocument(document.get());
        if (document->isLocked()) {
            result.error = QStringLiteral("PDF is locked");
        } else {
            result.pdfPageCount = document->numPages();
            result.pdfPage = 0;
            if (result.pdfPageCount > 0) {
                const std::unique_ptr<Poppler::Page> page = document->page(0);
                result.image = renderPdfPage(page.get());
                if (result.image.isNull()) {
                    result.error = QStringLiteral("Could not render PDF page");
                } else {
                    result.imageWidth = result.image.width();
                    result.imageHeight = result.image.height();
                    result.imageKey = QStringLiteral("pdf/%1/0").arg(generation);
                    result.imageSource = QStringLiteral("image://finditpreview/%1").arg(result.imageKey);
                }
            } else {
                result.error = QStringLiteral("PDF has no pages");
            }
        }
        if (pdfSlot) {
            QMutexLocker lock(&pdfSlot->mutex);
            if (pdfSlot->generation == generation)
                pdfSlot->document = std::move(document);
        }
        return result;
    }

    if (isImageSuffix(suffix)) {
        result.kind = QStringLiteral("image");
        QString error;
        result.image = readPreviewImage(path, &error);
        if (result.image.isNull()) {
            result.error = error.isEmpty() ? QStringLiteral("Could not decode image") : error;
            return result;
        }
        result.imageWidth = result.image.width();
        result.imageHeight = result.image.height();
        result.imageKey = QStringLiteral("img/%1").arg(generation);
        result.imageSource = QStringLiteral("image://finditpreview/%1").arg(result.imageKey);
        return result;
    }

    if (isMarkdownSuffix(suffix)) {
        finishText(&result, info, fileFlags, QStringLiteral("markdown"), readTextFile(path, info.size()), {}, true);
        return result;
    }

    if (isCodeSuffix(suffix) || isSpecialCodeName(baseName)) {
        const QString syntax = isSpecialCodeName(baseName) ? baseName : suffixRaw;
        finishText(&result, info, fileFlags, QStringLiteral("code"), readTextFile(path, info.size()), syntax, true);
        return result;
    }

    if (isTextSuffix(suffix)) {
        finishText(&result, info, fileFlags, QStringLiteral("text"), readTextFile(path, info.size()), {}, false);
        return result;
    }

    // "Any other file <= 512 KiB with no NUL" is text. Media is only reached when
    // that rule does not match (larger file, a NUL byte, or unreadable).
    if (info.isFile() && info.size() >= 0 && info.size() <= kMaxTextBytes) {
        const TextRead read = readTextFile(path, info.size());
        if (read.ok && !read.hasNul) {
            result.kind = QStringLiteral("text");
            result.text = read.text;
            result.truncated = false;
            result.editable = isRealLocalWritable(info, fileFlags);
            return result;
        }
        if (!read.ok && !isVideoSuffix(suffix) && !isAudioSuffix(suffix)) {
            result.kind = QStringLiteral("binary");
            result.error = read.error;
            return result;
        }
    }

    if (isVideoSuffix(suffix) || isAudioSuffix(suffix)) {
        result.kind = QStringLiteral("media");
        result.mediaKind = isVideoSuffix(suffix) ? QStringLiteral("video") : QStringLiteral("audio");
        return result;
    }

    result.kind = QStringLiteral("binary");
    return result;
}

class CodeHighlighter : public QSyntaxHighlighter
{
public:
    CodeHighlighter()
        : QSyntaxHighlighter(static_cast<QObject *>(nullptr))
    {
        m_commentFormat.setForeground(QColor(106, 153, 85));
        m_stringFormat.setForeground(QColor(206, 145, 120));
        m_numberFormat.setForeground(QColor(181, 206, 168));
        setSyntax(QString());
    }

    void setSyntax(const QString &syntax)
    {
        const QString key = syntax.toLower();
        m_lineSlash = false;
        m_hash = false;
        m_dash = false;
        m_block = false;
        m_html = false;
        m_lua = false;
        m_triple = false;
        m_backtick = false;
        m_singleQuote = true;
        if (key == QLatin1String("py")) {
            m_hash = true;
            m_triple = true;
        } else if (key == QLatin1String("sh") || key == QLatin1String("bash") || key == QLatin1String("zsh")
                   || key == QLatin1String("pkgbuild")) {
            m_hash = true;
            m_backtick = true;
        } else if (key == QLatin1String("toml") || key == QLatin1String("yaml") || key == QLatin1String("yml")
                   || key == QLatin1String("makefile") || key == QLatin1String("dockerfile")
                   || key == QLatin1String("cmakelists.txt") || key == QLatin1String("cmake")) {
            m_hash = true;
        } else if (key == QLatin1String("sql")) {
            m_dash = true;
            m_block = true;
        } else if (key == QLatin1String("lua")) {
            m_dash = true;
            m_lua = true;
        } else if (key == QLatin1String("html") || key == QLatin1String("xml")) {
            m_html = true;
        } else if (key == QLatin1String("css")) {
            m_block = true;
        } else if (key == QLatin1String("json")) {
            m_singleQuote = false;
        } else {
            m_lineSlash = true;
            m_block = true;
            if (key == QLatin1String("js") || key == QLatin1String("ts") || key == QLatin1String("tsx")
                || key == QLatin1String("jsx") || key == QLatin1String("qml") || key == QLatin1String("go")) {
                m_backtick = true;
            }
        }
    }

protected:
    void highlightBlock(const QString &text) override
    {
        // Lines longer than 4000 characters stay uncolored, but the multiline
        // scan still updates the block state.
        const bool paint = text.size() <= kMaxHighlightChars;
        int state = previousBlockState();
        if (state < 0)
            state = Normal;

        const int n = text.size();
        int i = 0;
        auto paintAt = [&](int start, int length, const QTextCharFormat &format) {
            if (paint && length > 0)
                setFormat(start, length, format);
        };

        if (state == BlockComment || state == HtmlComment || state == LuaComment || state == StrD || state == StrS
            || state == StrB || state == Str3D || state == Str3S) {
            bool closed = false;
            const int end = finishOpenToken(text, 0, state, &closed);
            const QTextCharFormat &format = (state == StrD || state == StrS || state == StrB || state == Str3D
                                              || state == Str3S)
                ? m_stringFormat
                : m_commentFormat;
            paintAt(0, end, format);
            if (!closed) {
                setCurrentBlockState(state);
                return;
            }
            i = end;
            state = Normal;
        }

        while (i < n) {
            const QChar c = text.at(i);
            if (m_lineSlash && c == QLatin1Char('/') && i + 1 < n && text.at(i + 1) == QLatin1Char('/')) {
                paintAt(i, n - i, m_commentFormat);
                setCurrentBlockState(Normal);
                return;
            }
            if (m_hash && c == QLatin1Char('#')) {
                paintAt(i, n - i, m_commentFormat);
                setCurrentBlockState(Normal);
                return;
            }
            if (m_dash && c == QLatin1Char('-') && i + 1 < n && text.at(i + 1) == QLatin1Char('-')) {
                if (m_lua && i + 3 < n && text.at(i + 2) == QLatin1Char('[') && text.at(i + 3) == QLatin1Char('[')) {
                    bool closed = false;
                    const int end = scanMarker(text, i + 4, QLatin1String("]]"), &closed);
                    paintAt(i, end - i, m_commentFormat);
                    if (!closed) {
                        setCurrentBlockState(LuaComment);
                        return;
                    }
                    i = end;
                    continue;
                }
                paintAt(i, n - i, m_commentFormat);
                setCurrentBlockState(Normal);
                return;
            }
            if (m_block && c == QLatin1Char('/') && i + 1 < n && text.at(i + 1) == QLatin1Char('*')) {
                bool closed = false;
                const int end = scanMarker(text, i + 2, QLatin1String("*/"), &closed);
                paintAt(i, end - i, m_commentFormat);
                if (!closed) {
                    setCurrentBlockState(BlockComment);
                    return;
                }
                i = end;
                continue;
            }
            if (m_html && c == QLatin1Char('<') && i + 3 < n && text.at(i + 1) == QLatin1Char('!')
                && text.at(i + 2) == QLatin1Char('-') && text.at(i + 3) == QLatin1Char('-')) {
                bool closed = false;
                const int end = scanMarker(text, i + 4, QLatin1String("-->"), &closed);
                paintAt(i, end - i, m_commentFormat);
                if (!closed) {
                    setCurrentBlockState(HtmlComment);
                    return;
                }
                i = end;
                continue;
            }
            if (c == QLatin1Char('"') || (m_singleQuote && c == QLatin1Char('\''))
                || (m_backtick && c == QLatin1Char('`'))) {
                if (m_triple && c == QLatin1Char('"') && i + 2 < n && text.at(i + 1) == QLatin1Char('"')
                    && text.at(i + 2) == QLatin1Char('"')) {
                    bool closed = false;
                    const int end = scanMarker(text, i + 3, QLatin1String("\"\"\""), &closed);
                    paintAt(i, end - i, m_stringFormat);
                    if (!closed) {
                        setCurrentBlockState(Str3D);
                        return;
                    }
                    i = end;
                    continue;
                }
                if (m_triple && c == QLatin1Char('\'') && i + 2 < n && text.at(i + 1) == QLatin1Char('\'')
                    && text.at(i + 2) == QLatin1Char('\'')) {
                    bool closed = false;
                    const int end = scanMarker(text, i + 3, QLatin1String("'''"), &closed);
                    paintAt(i, end - i, m_stringFormat);
                    if (!closed) {
                        setCurrentBlockState(Str3S);
                        return;
                    }
                    i = end;
                    continue;
                }
                const int which = c == QLatin1Char('"') ? StrD : c == QLatin1Char('\'') ? StrS : StrB;
                bool closed = false;
                const int end = scanQuote(text, i + 1, c, &closed);
                paintAt(i, end - i, m_stringFormat);
                if (!closed) {
                    setCurrentBlockState(which);
                    return;
                }
                i = end;
                continue;
            }
            const bool identBefore = i > 0 && (text.at(i - 1).isLetterOrNumber() || text.at(i - 1) == QLatin1Char('_'));
            if (!identBefore && (c.isDigit() || (c == QLatin1Char('.') && i + 1 < n && text.at(i + 1).isDigit()))) {
                const int start = i;
                if (c == QLatin1Char('0') && i + 1 < n
                    && (text.at(i + 1) == QLatin1Char('x') || text.at(i + 1) == QLatin1Char('X'))) {
                    i += 2;
                    while (i < n && isHex(text.at(i)))
                        ++i;
                } else {
                    ++i;
                    while (i < n && (text.at(i).isDigit() || text.at(i) == QLatin1Char('.')))
                        ++i;
                }
                paintAt(start, i - start, m_numberFormat);
                continue;
            }
            ++i;
        }
        setCurrentBlockState(Normal);
    }

private:
    enum State {
        Normal = 0,
        BlockComment = 1,
        HtmlComment = 2,
        LuaComment = 3,
        StrD = 10,
        StrS = 11,
        StrB = 12,
        Str3D = 13,
        Str3S = 14
    };

    static bool isHex(QChar c)
    {
        return c.isDigit() || (c >= QLatin1Char('a') && c <= QLatin1Char('f'))
            || (c >= QLatin1Char('A') && c <= QLatin1Char('F'));
    }

    static int scanMarker(const QString &text, int from, QLatin1String marker, bool *closed)
    {
        const int end = text.indexOf(marker, from);
        if (end < 0) {
            *closed = false;
            return text.size();
        }
        *closed = true;
        return end + int(marker.size());
    }

    static int scanQuote(const QString &text, int from, QChar quote, bool *closed)
    {
        const int n = text.size();
        int i = from;
        while (i < n) {
            if (text.at(i) == QLatin1Char('\\')) {
                i += (i + 1 < n) ? 2 : 1;
                continue;
            }
            if (text.at(i) == quote) {
                *closed = true;
                return i + 1;
            }
            ++i;
        }
        *closed = false;
        return n;
    }

    int finishOpenToken(const QString &text, int from, int state, bool *closed) const
    {
        switch (state) {
        case BlockComment:
            return scanMarker(text, from, QLatin1String("*/"), closed);
        case HtmlComment:
            return scanMarker(text, from, QLatin1String("-->"), closed);
        case LuaComment:
            return scanMarker(text, from, QLatin1String("]]"), closed);
        case StrD:
            return scanQuote(text, from, QLatin1Char('"'), closed);
        case StrS:
            return scanQuote(text, from, QLatin1Char('\''), closed);
        case StrB:
            return scanQuote(text, from, QLatin1Char('`'), closed);
        case Str3D:
            return scanMarker(text, from, QLatin1String("\"\"\""), closed);
        case Str3S:
            return scanMarker(text, from, QLatin1String("'''"), closed);
        default:
            *closed = true;
            return from;
        }
    }

    QTextCharFormat m_commentFormat;
    QTextCharFormat m_stringFormat;
    QTextCharFormat m_numberFormat;
    bool m_lineSlash = false;
    bool m_hash = false;
    bool m_dash = false;
    bool m_block = false;
    bool m_html = false;
    bool m_lua = false;
    bool m_triple = false;
    bool m_backtick = false;
    bool m_singleQuote = true;
};

void rememberImage(const std::shared_ptr<PreviewCache> &cache, quint64 generation, const QString &key,
                   const QImage &image, bool replace)
{
    if (!cache)
        return;
    QMutexLocker lock(&cache->mutex);
    if (replace || cache->acceptedGeneration != generation)
        cache->images.clear();
    cache->acceptedGeneration = generation;
    if (!key.isEmpty() && !image.isNull())
        cache->images.insert(key, image);
}

} // namespace

struct PreviewProvider::Private {
    std::shared_ptr<PreviewCache> cache = std::make_shared<PreviewCache>();
    std::shared_ptr<PdfSlot> pdfSlot = std::make_shared<PdfSlot>();
    FinditImageProvider *imageProvider = nullptr;
    bool imageProviderInstalled = false;
    QPointer<QQuickTextDocument> textDocument;
    std::unique_ptr<CodeHighlighter> highlighter;
    std::unique_ptr<Poppler::Document> pdf;
    quint64 pdfJob = 0;
    bool updatingDocument = false;
    QMetaObject::Connection contentsConnection;
};

PreviewProvider::PreviewProvider(QObject *parent)
    : QObject(parent)
    , m_private(std::make_unique<Private>())
{
    m_kind = QStringLiteral("empty");
    m_private->imageProvider = new FinditImageProvider(m_private->cache);
    m_private->highlighter = std::make_unique<CodeHighlighter>();
}

PreviewProvider::~PreviewProvider()
{
    if (!m_private)
        return;
    if (m_private->highlighter)
        m_private->highlighter->setDocument(nullptr);
    if (m_private->imageProvider && !m_private->imageProviderInstalled) {
        delete m_private->imageProvider;
        m_private->imageProvider = nullptr;
    } else if (m_private->imageProvider) {
        m_private->imageProvider->detach();
        m_private->imageProvider = nullptr;
    }
    m_private->pdf.reset();
}

void PreviewProvider::setEngine(EngineBridge *engine)
{
    m_engine = engine;
}

void PreviewProvider::installImageProvider(QQmlEngine *engine)
{
    if (!engine || !m_private || !m_private->imageProvider || m_private->imageProviderInstalled)
        return;
    engine->addImageProvider(QStringLiteral("finditpreview"), m_private->imageProvider);
    m_private->imageProviderInstalled = true;
    connect(engine, &QObject::destroyed, this, [this]() {
        if (!m_private)
            return;
        // QQmlEngine already deleted the provider in its destructor.
        m_private->imageProvider = nullptr;
        m_private->imageProviderInstalled = false;
    });
}

bool PreviewProvider::dirty() const
{
    return m_editing && m_editedText != m_savedText;
}

namespace {

QTextDocument *attachedDocument(const QPointer<QQuickTextDocument> &quick)
{
    return quick ? quick->textDocument() : nullptr;
}

} // namespace

void PreviewProvider::load(const QString &path, quint32 fileId, quint32 hitFlags, quint32 fileFlags)
{
    const quint64 generation = ++m_generation;
    ++m_private->pdfJob;
    {
        QMutexLocker lock(&m_private->pdfSlot->mutex);
        m_private->pdfSlot->generation = generation;
        m_private->pdfSlot->document.reset();
    }
    m_private->pdf.reset();
    rememberImage(m_private->cache, 0, {}, {}, true);

    m_path = path;
    m_fileId = fileId;
    m_hitFlags = hitFlags;
    m_fileFlags = fileFlags;
    m_kind = QStringLiteral("empty");
    m_text.clear();
    m_editedText.clear();
    m_savedText.clear();
    m_editable = false;
    m_editing = false;
    m_truncated = false;
    m_error.clear();
    m_pdfPageCount = 0;
    m_pdfPage = 0;
    m_imageSource.clear();
    m_imageWidth = 0;
    m_imageHeight = 0;
    m_directoryEntries.clear();
    m_directoryCount = 0;
    m_directoryTruncated = false;
    m_sizeText.clear();
    m_mtimeText.clear();
    m_permissions.clear();
    m_symlinkTarget.clear();
    m_offline = (fileFlags & (1u << 4)) != 0;
    m_mediaKind.clear();
    m_snippets.clear();
    m_snippetIndex = -1;
    m_syntax.clear();
    if (QTextDocument *doc = attachedDocument(m_private->textDocument)) {
        m_private->updatingDocument = true;
        if (m_private->highlighter)
            m_private->highlighter->setDocument(nullptr);
        doc->clear();
        m_private->updatingDocument = false;
    }
    emit changed();

    if (path.isEmpty())
        return;

    auto pdfSlot = m_private->pdfSlot;
    auto *watcher = new QFutureWatcher<WorkerResult>(this);
    connect(watcher, &QFutureWatcher<WorkerResult>::finished, this, [this, watcher, generation]() {
        WorkerResult result = watcher->result();
        watcher->deleteLater();
        if (generation != m_generation)
            return;

        m_kind = result.kind;
        m_error = result.error;
        m_truncated = result.truncated;
        m_text = result.text;
        m_editedText = result.text;
        m_savedText = result.text;
        m_editable = result.editable;
        m_editing = false;
        m_syntax = result.syntax;
        m_sizeText = result.sizeText;
        m_mtimeText = result.mtimeText;
        m_permissions = result.permissions;
        m_symlinkTarget = result.symlinkTarget;
        m_offline = (m_fileFlags & (1u << 4)) != 0;
        m_mediaKind = result.mediaKind;
        m_directoryEntries = result.directoryEntries;
        m_directoryCount = result.directoryCount;
        m_directoryTruncated = result.directoryTruncated;
        m_pdfPageCount = result.pdfPageCount;
        m_pdfPage = result.pdfPage;
        m_imageWidth = result.imageWidth;
        m_imageHeight = result.imageHeight;
        m_imageSource = result.imageSource;
        m_snippets.clear();
        m_snippetIndex = -1;

        {
            QMutexLocker lock(&m_private->pdfSlot->mutex);
            if (m_private->pdfSlot->generation == generation)
                m_private->pdf = std::move(m_private->pdfSlot->document);
        }
        rememberImage(m_private->cache, generation, result.imageKey, result.image, true);

        const bool snippetKind = m_kind == QLatin1String("text") || m_kind == QLatin1String("code")
            || m_kind == QLatin1String("markdown") || m_kind == QLatin1String("pdf");
        if (generation != m_generation)
            return;
        if (snippetKind && m_error.isEmpty() && (m_hitFlags & (1u << 6)) != 0 && m_fileId != 0 && m_engine) {
            m_snippets = m_engine->contentSnippets(m_fileId, QString());
            m_snippetIndex = m_snippets.isEmpty() ? -1 : 0;
        }
        if (generation != m_generation)
            return;
        if (m_private->textDocument)
            prepareDocument(m_private->textDocument.data());
        if (generation != m_generation)
            return;
        emit changed();
    });
    watcher->setFuture(QtConcurrent::run([path, fileFlags, generation, pdfSlot]() {
        try {
            return buildPreview(path, fileFlags, generation, pdfSlot);
        } catch (const std::exception &ex) {
            WorkerResult failed;
            failed.kind = QStringLiteral("unavailable");
            failed.error = QString::fromUtf8(ex.what());
            return failed;
        } catch (...) {
            WorkerResult failed;
            failed.kind = QStringLiteral("unavailable");
            failed.error = QStringLiteral("Preview failed");
            return failed;
        }
    }));
}

void PreviewProvider::clear()
{
    ++m_generation;
    ++m_private->pdfJob;
    {
        QMutexLocker lock(&m_private->pdfSlot->mutex);
        m_private->pdfSlot->generation = m_generation;
        m_private->pdfSlot->document.reset();
    }
    m_private->pdf.reset();
    rememberImage(m_private->cache, 0, {}, {}, true);

    m_kind = QStringLiteral("empty");
    m_path.clear();
    m_fileId = 0;
    m_hitFlags = 0;
    m_fileFlags = 0;
    m_text.clear();
    m_editedText.clear();
    m_savedText.clear();
    m_editable = false;
    m_editing = false;
    m_truncated = false;
    m_error.clear();
    m_pdfPageCount = 0;
    m_pdfPage = 0;
    m_imageSource.clear();
    m_imageWidth = 0;
    m_imageHeight = 0;
    m_directoryEntries.clear();
    m_directoryCount = 0;
    m_directoryTruncated = false;
    m_sizeText.clear();
    m_mtimeText.clear();
    m_permissions.clear();
    m_symlinkTarget.clear();
    m_offline = false;
    m_mediaKind.clear();
    m_snippets.clear();
    m_snippetIndex = -1;
    m_syntax.clear();
    if (QTextDocument *doc = attachedDocument(m_private->textDocument)) {
        m_private->updatingDocument = true;
        if (m_private->highlighter)
            m_private->highlighter->setDocument(nullptr);
        doc->clear();
        m_private->updatingDocument = false;
    }
    emit changed();
}

void PreviewProvider::beginEdit()
{
    if (!m_editable || m_editing)
        return;
    m_editing = true;
    if (m_kind == QLatin1String("markdown")) {
        if (QTextDocument *doc = attachedDocument(m_private->textDocument)) {
            m_private->updatingDocument = true;
            if (m_private->highlighter)
                m_private->highlighter->setDocument(nullptr);
            doc->setPlainText(m_editedText);
            m_private->updatingDocument = false;
        }
    }
    emit changed();
}

void PreviewProvider::cancelEdit()
{
    if (!m_editing && m_editedText == m_savedText)
        return;
    m_editedText = m_savedText;
    m_editing = false;
    if (m_private->textDocument)
        prepareDocument(m_private->textDocument.data());
    emit changed();
}

bool PreviewProvider::save()
{
    if (!m_editable || m_path.isEmpty()) {
        m_error = QStringLiteral("File is not editable");
        emit saveFinished(false, m_error);
        emit changed();
        return false;
    }

    QString body;
    QTextDocument *doc = attachedDocument(m_private->textDocument);
    // Rendered markdown is not the file. Edit mode puts the source back first.
    if (doc && (m_editing || m_kind != QLatin1String("markdown")))
        body = doc->toRawText();
    else
        body = m_editedText;
    body.replace(QChar(0x2029), QLatin1Char('\n'));

    QSaveFile file(m_path);
    file.setDirectWriteFallback(false);
    if (!file.open(QIODevice::WriteOnly)) {
        m_error = file.errorString().isEmpty() ? QStringLiteral("Could not save file") : file.errorString();
        emit saveFinished(false, m_error);
        emit changed();
        return false;
    }
    const QByteArray bytes = body.toUtf8();
    if (file.write(bytes) != bytes.size()) {
        m_error = file.errorString().isEmpty() ? QStringLiteral("Could not save file") : file.errorString();
        file.cancelWriting();
        emit saveFinished(false, m_error);
        emit changed();
        return false;
    }
    if (!file.commit()) {
        m_error = file.errorString().isEmpty() ? QStringLiteral("Could not save file") : file.errorString();
        emit saveFinished(false, m_error);
        emit changed();
        return false;
    }

    m_text = body;
    m_editedText = body;
    m_savedText = body;
    m_error.clear();
    emit saveFinished(true, QString());
    emit changed();
    return true;
}

void PreviewProvider::setEditedText(const QString &text)
{
    if (m_editedText == text)
        return;
    m_editedText = text;
    emit changed();
}

void PreviewProvider::nextPdfPage()
{
    setPdfPage(m_pdfPage + 1);
}

void PreviewProvider::prevPdfPage()
{
    setPdfPage(m_pdfPage - 1);
}

void PreviewProvider::setPdfPage(int page)
{
    if (m_kind != QLatin1String("pdf") || m_pdfPageCount <= 0 || m_path.isEmpty())
        return;
    if (page < 0)
        page = 0;
    if (page >= m_pdfPageCount)
        page = m_pdfPageCount - 1;
    if (page == m_pdfPage && !m_imageSource.isEmpty())
        return;

    const QString key = QStringLiteral("pdf/%1/%2").arg(m_generation).arg(page);
    QImage cached;
    {
        QMutexLocker lock(&m_private->cache->mutex);
        if (m_private->cache->acceptedGeneration == m_generation)
            cached = m_private->cache->images.value(key);
    }
    if (!cached.isNull()) {
        // Drop an in-flight render so it cannot overwrite this cached page.
        ++m_private->pdfJob;
        m_pdfPage = page;
        m_imageWidth = cached.width();
        m_imageHeight = cached.height();
        m_imageSource = QStringLiteral("image://finditpreview/%1").arg(key);
        m_error.clear();
        emit changed();
        return;
    }

    const quint64 generation = m_generation;
    const quint64 job = ++m_private->pdfJob;
    const QString path = m_path;
    m_pdfPage = page;
    emit changed();

    struct PdfRenderResult {
        quint64 generation = 0;
        quint64 job = 0;
        int page = 0;
        QImage image;
        QString error;
    };

    auto *watcher = new QFutureWatcher<PdfRenderResult>(this);
    connect(watcher, &QFutureWatcher<PdfRenderResult>::finished, this, [this, watcher]() {
        const PdfRenderResult result = watcher->result();
        watcher->deleteLater();
        if (result.generation != m_generation || result.job != m_private->pdfJob)
            return;
        if (result.image.isNull()) {
            m_error = result.error.isEmpty() ? QStringLiteral("Could not render PDF page") : result.error;
            emit changed();
            return;
        }
        const QString imageKey = QStringLiteral("pdf/%1/%2").arg(result.generation).arg(result.page);
        rememberImage(m_private->cache, result.generation, imageKey, result.image, false);
        m_pdfPage = result.page;
        m_imageWidth = result.image.width();
        m_imageHeight = result.image.height();
        m_imageSource = QStringLiteral("image://finditpreview/%1").arg(imageKey);
        m_error.clear();
        emit changed();
    });
    watcher->setFuture(QtConcurrent::run([path, page, generation, job]() {
        PdfRenderResult result;
        result.generation = generation;
        result.job = job;
        result.page = page;
        try {
            std::unique_ptr<Poppler::Document> document = Poppler::Document::load(path);
            if (!document || document->isLocked()) {
                result.error = QStringLiteral("Could not open PDF");
                return result;
            }
            configurePdfDocument(document.get());
            if (page < 0 || page >= document->numPages()) {
                result.error = QStringLiteral("PDF page out of range");
                return result;
            }
            const std::unique_ptr<Poppler::Page> pdfPage = document->page(page);
            result.image = renderPdfPage(pdfPage.get());
            if (result.image.isNull())
                result.error = QStringLiteral("Could not render PDF page");
        } catch (const std::exception &ex) {
            result.error = QString::fromUtf8(ex.what());
        } catch (...) {
            result.error = QStringLiteral("Could not render PDF page");
        }
        return result;
    }));
}

void PreviewProvider::nextSnippet()
{
    if (m_snippets.isEmpty())
        return;
    const int next = m_snippetIndex < 0 ? 0 : m_snippetIndex + 1;
    if (next >= m_snippets.size() || next == m_snippetIndex)
        return;
    m_snippetIndex = next;
    emit changed();
}

void PreviewProvider::prevSnippet()
{
    if (m_snippets.isEmpty() || m_snippetIndex <= 0)
        return;
    --m_snippetIndex;
    emit changed();
}

void PreviewProvider::prepareDocument(QQuickTextDocument *document)
{
    if (m_private->contentsConnection)
        QObject::disconnect(m_private->contentsConnection);
    m_private->contentsConnection = {};
    m_private->textDocument = document;
    if (m_private->highlighter)
        m_private->highlighter->setDocument(nullptr);

    QTextDocument *doc = attachedDocument(m_private->textDocument);
    if (!doc)
        return;

    m_private->contentsConnection = connect(doc, &QTextDocument::contentsChanged, this, [this]() {
        if (!m_private || m_private->updatingDocument)
            return;
        if (m_kind == QLatin1String("markdown") && !m_editing)
            return;
        QTextDocument *current = attachedDocument(m_private->textDocument);
        if (!current)
            return;
        QString raw = current->toRawText();
        raw.replace(QChar(0x2029), QLatin1Char('\n'));
        setEditedText(raw);
    });

    m_private->updatingDocument = true;
    if (m_kind == QLatin1String("code")) {
        if (!m_private->highlighter)
            m_private->highlighter = std::make_unique<CodeHighlighter>();
        m_private->highlighter->setSyntax(m_syntax);
        m_private->highlighter->setDocument(doc);
        doc->setPlainText(m_editing ? m_editedText : m_text);
        // setDocument defers highlighting to a timer; apply it before returning.
        m_private->highlighter->rehighlight();
    } else if (m_kind == QLatin1String("markdown") && m_editing) {
        doc->setPlainText(m_editedText);
    } else if (m_kind == QLatin1String("markdown")) {
        doc->setMarkdown(stripRemoteImages(m_text));
    } else if (m_kind == QLatin1String("text")) {
        doc->setPlainText(m_editing ? m_editedText : m_text);
    } else {
        doc->clear();
    }
    m_private->updatingDocument = false;
}
