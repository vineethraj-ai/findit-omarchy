#include "settings_store.h"

#include <QDir>
#include <QFile>
#include <QFileInfo>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QSaveFile>

#include <algorithm>
#include <cmath>
#include <limits>

namespace {

QString chopTrailingSlashes(QString path) {
    while (path.endsWith(QLatin1Char('/')) && path.size() > 1)
        path.chop(1);
    return path;
}

// Absolute XDG dir when set, otherwise $HOME plus the usual suffix.
QString xdgOrHome(const char *env, const char *homeSuffix) {
    const QString xdg = qEnvironmentVariable(env);
    if (!xdg.isEmpty() && QDir::isAbsolutePath(xdg))
        return chopTrailingSlashes(xdg);
    QString home = qEnvironmentVariable("HOME");
    if (home.isEmpty())
        home = QDir::homePath();
    return chopTrailingSlashes(home) + QLatin1String(homeSuffix);
}

QJsonArray toJsonArray(const QStringList &list) {
    QJsonArray array;
    for (const QString &item : list)
        array.append(item);
    return array;
}

// JSON numbers arrive as doubles or as Qt integers. Reject fractions.
bool wholeNumber(const QJsonValue &value, qulonglong *out) {
    if (value.isBool() || value.isNull() || value.isUndefined() || value.isString() || value.isArray()
        || value.isObject())
        return false;
    const QVariant variant = value.toVariant();
    switch (variant.typeId()) {
    case QMetaType::Int:
    case QMetaType::UInt:
    case QMetaType::LongLong:
    case QMetaType::ULongLong:
    case QMetaType::Double:
    case QMetaType::Float:
        break;
    default:
        return false;
    }
    bool ok = false;
    const double number = variant.toDouble(&ok);
    if (!ok || !std::isfinite(number) || number < 0.0 || std::floor(number) != number)
        return false;
    if (number > static_cast<double>(std::numeric_limits<qulonglong>::max()))
        return false;
    *out = static_cast<qulonglong>(number);
    return true;
}

struct State {
    QStringList roots;
    QStringList excludeNames;
    QStringList excludePaths;
    bool indexHidden = false;
    bool indexContent = true;
    qulonglong contentMaxBytes = 2097152;
    bool indexTags = true;
    bool keepOfflineVolumes = true;
    int maxResults = 100;
    QString windowMode;
    bool residentMode = true;
    bool enableLiveSocket = true;
    QString validationError;
    bool operator==(const State &other) const {
        return roots == other.roots && excludeNames == other.excludeNames && excludePaths == other.excludePaths
            && indexHidden == other.indexHidden && indexContent == other.indexContent
            && contentMaxBytes == other.contentMaxBytes && indexTags == other.indexTags
            && keepOfflineVolumes == other.keepOfflineVolumes && maxResults == other.maxResults
            && windowMode == other.windowMode && residentMode == other.residentMode
            && enableLiveSocket == other.enableLiveSocket && validationError == other.validationError;
    }
};

} // namespace

SettingsStore::SettingsStore(const QString &filePath, QObject *parent)
    : QObject(parent), m_path(filePath.isEmpty() ? defaultConfigPath() : filePath) {
    load();
}

QString SettingsStore::ignoreFile() const {
    const QString candidate = QDir(QFileInfo(m_path).path()).filePath(QStringLiteral("ignore"));
    return QFileInfo(candidate).isFile() ? candidate : QString();
}

QString SettingsStore::defaultConfigPath() {
    return xdgOrHome("XDG_CONFIG_HOME", "/.config") + QStringLiteral("/findit/settings.json");
}

QString SettingsStore::defaultAppSupportPath() {
    return xdgOrHome("XDG_DATA_HOME", "/.local/share") + QStringLiteral("/findit");
}

QStringList SettingsStore::defaultExcludeNames() {
    return {QStringLiteral(".git"),        QStringLiteral("node_modules"), QStringLiteral("target"),
            QStringLiteral(".cache"),       QStringLiteral("__pycache__"),  QStringLiteral(".venv"),
            QStringLiteral(".snapshots"),   QStringLiteral(".cargo"),       QStringLiteral(".rustup")};
}

QStringList SettingsStore::defaultExcludePaths() {
    QString home = qEnvironmentVariable("HOME");
    if (home.isEmpty())
        home = QDir::homePath();
    home = chopTrailingSlashes(home);
    if (home.isEmpty() || home == QLatin1String("/") || !QDir::isAbsolutePath(home))
        return {};
    return {home + QStringLiteral("/.local/share/Trash"), home + QStringLiteral("/.local/share/Steam"),
            home + QStringLiteral("/.local/share/flatpak")};
}

QString SettingsStore::validateRoot(const QString &path) const {
    if (path.isEmpty())
        return QStringLiteral("A search root cannot be empty.");
    if (path == QLatin1String("/"))
        return tr("The filesystem root is not a search root");
    if (!QDir::isAbsolutePath(path))
        return QStringLiteral("A search root must be an absolute path.");
    const QStringList blocked{QStringLiteral("/proc"), QStringLiteral("/sys"), QStringLiteral("/dev"),
                              QStringLiteral("/run")};
    for (const QString &prefix : blocked) {
        if (path == prefix || path.startsWith(prefix + QLatin1Char('/')))
            return QStringLiteral("System directories cannot be a search root.");
    }
    return {};
}

bool SettingsStore::addRoot(const QString &path) {
    const QString error = validateRoot(path);
    if (!error.isEmpty()) {
        if (m_validationError != error) {
            m_validationError = error;
            emit changed();
        }
        return false;
    }
    if (m_roots.contains(path))
        return true;
    m_roots.append(path);
    if (!save()) {
        m_roots.removeLast();
        emit changed();
        return false;
    }
    emit changed();
    return true;
}

bool SettingsStore::removeRoot(const QString &path) {
    if (!m_roots.contains(path))
        return false;
    const QStringList previous = m_roots;
    m_roots.removeAll(path);
    if (!save()) {
        m_roots = previous;
        emit changed();
        return false;
    }
    emit changed();
    return true;
}

void SettingsStore::setExcludeNames(const QStringList &names) {
    if (m_excludeNames == names)
        return;
    const QStringList previous = m_excludeNames;
    m_excludeNames = names;
    if (!save())
        m_excludeNames = previous;
    emit changed();
}

void SettingsStore::setExcludePaths(const QStringList &paths) {
    if (m_excludePaths == paths)
        return;
    const QStringList previous = m_excludePaths;
    m_excludePaths = paths;
    if (!save())
        m_excludePaths = previous;
    emit changed();
}

bool SettingsStore::addExcludePath(const QString &path) {
    const QString clean = QDir::cleanPath(path.trimmed());
    if (clean.isEmpty() || !clean.startsWith(QLatin1Char('/'))) {
        m_validationError = QStringLiteral("Excluded path must be an absolute path.");
        emit changed();
        return false;
    }
    m_validationError.clear();
    if (m_excludePaths.contains(clean)) {
        emit changed();
        return true;
    }
    const QStringList previous = m_excludePaths;
    m_excludePaths.append(clean);
    if (!save()) {
        m_excludePaths = previous;
        emit changed();
        return false;
    }
    emit changed();
    return true;
}

bool SettingsStore::removeExcludePath(const QString &path) {
    if (!m_excludePaths.contains(path))
        return false;
    m_validationError.clear();
    const QStringList previous = m_excludePaths;
    m_excludePaths.removeAll(path);
    if (!save()) {
        m_excludePaths = previous;
        emit changed();
        return false;
    }
    emit changed();
    return true;
}

void SettingsStore::setIndexHidden(bool value) {
    if (m_indexHidden == value)
        return;
    const bool previous = m_indexHidden;
    m_indexHidden = value;
    if (!save())
        m_indexHidden = previous;
    emit changed();
}

void SettingsStore::setIndexContent(bool value) {
    if (m_indexContent == value)
        return;
    const bool previous = m_indexContent;
    m_indexContent = value;
    if (!save())
        m_indexContent = previous;
    emit changed();
}

void SettingsStore::setContentMaxBytes(qulonglong value) {
    if (value == 0) {
        const QString error = QStringLiteral("Content size limit cannot be zero.");
        if (m_validationError != error) {
            m_validationError = error;
            emit changed();
        }
        return;
    }
    if (m_contentMaxBytes == value)
        return;
    const qulonglong previous = m_contentMaxBytes;
    m_contentMaxBytes = value;
    if (!save())
        m_contentMaxBytes = previous;
    emit changed();
}

void SettingsStore::setIndexTags(bool value) {
    if (m_indexTags == value)
        return;
    const bool previous = m_indexTags;
    m_indexTags = value;
    if (!save())
        m_indexTags = previous;
    emit changed();
}

void SettingsStore::setKeepOfflineVolumes(bool value) {
    if (m_keepOfflineVolumes == value)
        return;
    const bool previous = m_keepOfflineVolumes;
    m_keepOfflineVolumes = value;
    if (!save())
        m_keepOfflineVolumes = previous;
    emit changed();
}

void SettingsStore::setMaxResults(int value) {
    value = std::clamp(value, 1, 1000);
    if (m_maxResults == value)
        return;
    const int previous = m_maxResults;
    m_maxResults = value;
    if (!save())
        m_maxResults = previous;
    emit changed();
}

void SettingsStore::setWindowMode(const QString &mode) {
    if (mode != QLatin1String("overlay") && mode != QLatin1String("window")) {
        const QString error = QStringLiteral("Window mode must be overlay or window.");
        if (m_validationError != error) {
            m_validationError = error;
            emit changed();
        }
        return;
    }
    if (m_windowMode == mode)
        return;
    const QString previous = m_windowMode;
    m_windowMode = mode;
    if (!save())
        m_windowMode = previous;
    emit changed();
}

void SettingsStore::setResidentMode(bool value) {
    if (m_residentMode == value)
        return;
    const bool previous = m_residentMode;
    m_residentMode = value;
    if (!save())
        m_residentMode = previous;
    emit changed();
}

void SettingsStore::setEnableLiveSocket(bool value) {
    if (m_enableLiveSocket == value)
        return;
    const bool previous = m_enableLiveSocket;
    m_enableLiveSocket = value;
    if (!save())
        m_enableLiveSocket = previous;
    emit changed();
}

bool SettingsStore::load() {
    const State before{m_roots,        m_excludeNames, m_excludePaths,      m_indexHidden,       m_indexContent,
                       m_contentMaxBytes, m_indexTags,  m_keepOfflineVolumes, m_maxResults,        m_windowMode,
                       m_residentMode,  m_enableLiveSocket, m_validationError};

    auto finish = [this, &before](bool ok) {
        const State after{m_roots,        m_excludeNames, m_excludePaths,      m_indexHidden,       m_indexContent,
                          m_contentMaxBytes, m_indexTags,  m_keepOfflineVolumes, m_maxResults,        m_windowMode,
                          m_residentMode,  m_enableLiveSocket, m_validationError};
        if (!(after == before))
            emit changed();
        return ok;
    };

    if (!QFileInfo::exists(m_path)) {
        applyDefaults();
        m_validationError.clear();
        return finish(save());
    }

    QFile file(m_path);
    if (!file.open(QIODevice::ReadOnly)) {
        applyDefaults();
        m_validationError = QStringLiteral("Could not read settings");
        return finish(false);
    }
    QJsonParseError parseError;
    const QJsonDocument document = QJsonDocument::fromJson(file.readAll(), &parseError);
    if (parseError.error != QJsonParseError::NoError || !document.isObject()) {
        applyDefaults();
        m_validationError = QStringLiteral("Could not read settings");
        return finish(false);
    }

    applyDefaults();
    m_validationError.clear();
    const QJsonObject object = document.object();

    if (object.contains(QStringLiteral("roots")) && object.value(QStringLiteral("roots")).isArray()) {
        QStringList roots;
        QString problem;
        for (const QJsonValue &item : object.value(QStringLiteral("roots")).toArray()) {
            if (!item.isString())
                continue;
            const QString path = item.toString();
            const QString error = validateRoot(path);
            if (!error.isEmpty()) {
                if (problem.isEmpty())
                    problem = error;
                continue;
            }
            roots.append(path);
        }
        m_roots = roots;
        if (!problem.isEmpty())
            m_validationError = problem;
    }

    auto takeStrings = [&](const char *key, QStringList *slot) {
        const QJsonValue value = object.value(QLatin1String(key));
        if (!object.contains(QLatin1String(key)) || !value.isArray())
            return;
        QStringList list;
        for (const QJsonValue &item : value.toArray()) {
            if (item.isString())
                list.append(item.toString());
        }
        *slot = list;
    };
    takeStrings("excludeNames", &m_excludeNames);
    takeStrings("excludePaths", &m_excludePaths);

    auto takeBool = [&](const char *key, bool *slot) {
        const QJsonValue value = object.value(QLatin1String(key));
        if (value.isBool())
            *slot = value.toBool();
    };
    takeBool("indexHidden", &m_indexHidden);
    takeBool("indexContent", &m_indexContent);
    takeBool("indexTags", &m_indexTags);
    takeBool("keepOfflineVolumes", &m_keepOfflineVolumes);
    takeBool("residentMode", &m_residentMode);
    takeBool("enableLiveSocket", &m_enableLiveSocket);

    qulonglong number = 0;
    if (wholeNumber(object.value(QStringLiteral("contentMaxBytes")), &number) && number >= 1)
        m_contentMaxBytes = number;
    if (wholeNumber(object.value(QStringLiteral("maxResults")), &number))
        m_maxResults = static_cast<int>(std::clamp<qulonglong>(number, 1, 1000));

    const QJsonValue mode = object.value(QStringLiteral("windowMode"));
    if (mode.isString()) {
        const QString text = mode.toString();
        if (text == QLatin1String("overlay") || text == QLatin1String("window"))
            m_windowMode = text;
        else if (m_validationError.isEmpty())
            m_validationError = QStringLiteral("Window mode must be overlay or window.");
    }

    return finish(true);
}

bool SettingsStore::save() {
    return write();
}

void SettingsStore::applyDefaults() {
    const QString home = QDir::homePath();
    m_roots.clear();
    if (!home.isEmpty() && home != QLatin1String("/"))
        m_roots << home;
    m_excludeNames = defaultExcludeNames();
    m_excludePaths = defaultExcludePaths();
    m_indexHidden = false;
    m_indexContent = true;
    m_contentMaxBytes = 2097152;
    m_indexTags = true;
    m_keepOfflineVolumes = true;
    m_maxResults = 100;
    m_windowMode = QStringLiteral("overlay");
    m_residentMode = true;
    m_enableLiveSocket = true;
}

bool SettingsStore::write() {
    const QString directory = QFileInfo(m_path).absolutePath();
    if (!QDir().mkpath(directory)) {
        m_validationError = tr("Could not save settings");
        return false;
    }

    QJsonObject object;
    object.insert(QStringLiteral("schemaVersion"), QJsonValue(1));
    object.insert(QStringLiteral("roots"), toJsonArray(m_roots));
    object.insert(QStringLiteral("excludeNames"), toJsonArray(m_excludeNames));
    object.insert(QStringLiteral("excludePaths"), toJsonArray(m_excludePaths));
    object.insert(QStringLiteral("indexHidden"), QJsonValue(m_indexHidden));
    object.insert(QStringLiteral("indexContent"), QJsonValue(m_indexContent));
    if (m_contentMaxBytes <= static_cast<qulonglong>(std::numeric_limits<qint64>::max()))
        object.insert(QStringLiteral("contentMaxBytes"), QJsonValue(static_cast<qint64>(m_contentMaxBytes)));
    else
        object.insert(QStringLiteral("contentMaxBytes"), QJsonValue(static_cast<double>(m_contentMaxBytes)));
    object.insert(QStringLiteral("indexTags"), QJsonValue(m_indexTags));
    object.insert(QStringLiteral("keepOfflineVolumes"), QJsonValue(m_keepOfflineVolumes));
    object.insert(QStringLiteral("maxResults"), QJsonValue(m_maxResults));
    object.insert(QStringLiteral("windowMode"), m_windowMode);
    object.insert(QStringLiteral("residentMode"), QJsonValue(m_residentMode));
    object.insert(QStringLiteral("enableLiveSocket"), QJsonValue(m_enableLiveSocket));

    QSaveFile file(m_path);
    file.setDirectWriteFallback(false);
    if (!file.open(QIODevice::WriteOnly)) {
        m_validationError = tr("Could not save settings");
        return false;
    }
    const QByteArray payload = QJsonDocument(object).toJson(QJsonDocument::Indented);
    if (file.write(payload) != payload.size() || !file.commit()) {
        m_validationError = tr("Could not save settings");
        return false;
    }
    m_validationError.clear();
    return true;
}
