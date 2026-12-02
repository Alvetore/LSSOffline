# LSS Offline

> [!IMPORTANT]
> **Дисклеймер**
>
> **LSS Offline** — это **неофициальный** open-source клиент сообщества для Android, предназначенный для локальной оффлайн-работы с собственными персонажами из [Long Story Short](https://longstoryshort.app/) и последующей синхронизации изменений.
>
> - Проект **не аффилирован** с командой Long Story Short и с Wizards of the Coast LLC.
> - В репозитории **нет** текстов, переводов, SRD-данных, базы заклинаний, исходников веб-приложения или логотипов/товарных знаков Long Story Short. Все веб-ассеты и данные персонажей загружаются пользователем на собственное устройство во время работы после авторизации в своём аккаунте.
> - Приложение не обходит авторизацию, серверные роли и [лимиты Long Story Short](https://longstoryshort.app/doc/main/limits/).
> - Взаимодействие с веб-интерфейсом и клиентским API (`api.longstoryshort.app`) основано на текущей веб-версии сервиса и не гарантируется официальной документацией LSS; при обновлениях сайта API или структура страниц могут измениться.
> - Права на оригинальный веб-сервис, статьи, переводы и интерфейс принадлежат [Long Story Short](https://longstoryshort.app/) (см. [Лицензию проекта](https://longstoryshort.app/doc/misc/license/)). Dungeons & Dragons и SRD — товарные знаки и материалы Wizards of the Coast LLC (SRD распространяется по лицензии CC-BY-4.0).

---

## Зачем нужно приложение

Мобильный клиент позволяет подготовить персонажей дома при подключении к интернету, полностью закрыть приложение и затем использовать листы за игровым столом без сети (в подвале, дороге или на выезде). После возвращения в сеть накопленные правки синхронизируются с аккаунтом LSS.

### Возможности

- **Оба вида листа персонажа** — **Интерактивный** (`/characters/digital/<id>`) и **Классический** (`/characters/builder/<id>/`), с переключением между ними на экране списка.
- **Полноценный оффлайн после одной синхронизации:**
  - статический Gatsby-бандл веб-клиента (HTML, JS, CSS, шрифты, `page-data.json`) сохраняется в локальный снапшот на устройстве;
  - персонажи, заклинания и кэш аватаров сохраняются в локальной базе SQLite (`Room`).
- **Очередь правок и разрешение конфликтов:**
  - локальные изменения переводят персонажа в статус `DIRTY` и при появлении сети автоматически отправляются в аккаунт через `WorkManager` (`SyncWorker`);
  - при одновременном изменении персонажа на устройстве и на сервере (`CONFLICT`) доступно разрешение конфликта: **Сохранить обе (копией в LSS)**, **Перезаписать версией с устройства** или **Загрузить с сервера**.
- **Оптимизации оффлайн-режима:**
  - мгновенный холодный старт без интернета (принудительный `LOAD_CACHE_ONLY` для WebView в оффлайне, быстрый таймаут при наличии локального кэша, кэширование DNS и немедленные синтетические ответы для отсутствующих ресурсов);
  - скрытие в оффлайне некэшируемой навигации сайта (`header.nav-wrap`, `footer.footer`) и кнопка «`← Список`» в верхней панели приложения;
  - кнопка **Автономный режим** для работы строго из локального кэша;
  - экспорт/печать листа оффлайн через системный `PrintManager` Android.

---

## Как устроено

Приложение представляет собой гибрид нативного Android-контейнера (Kotlin + Jetpack Compose + Material 3 + `WebView`) и веб-интерфейса Long Story Short:

```text
WebView (longstoryshort.app)
 ├── OfflineWebViewClient + ServiceWorkerClientCompat
 │    ├── UrlRouter (классификация URL: HTML / ассеты / API / аватары / телеметрия)
 │    └── Выдача HTML, JS/CSS/шрифтов, page-data.json и аватаров из локального кэша
 └── ApiBridgeController (JS-мост для fetch / XHR / cookies / online-событий)
      └── LocalApiRouter
           ├── Онлайн: обращение к api.longstoryshort.app + обновление кэша в Room
           └── Оффлайн: чтение Room + применение патчей через SyncEngine / CharacterDocumentMerger
```

### Структура проекта

- `app/src/main/java/app/lss/offline/core/` — платформо-независимая Kotlin-логика:
  - `UrlRouter` — маршрутизация URL сайта, API, аватаров и `[id]` шаблонов `page-data.json`;
  - `GatsbyBundleParser` — извлечение чанков, ассетов и шрифтов из Gatsby-сборки;
  - `CharacterDocumentMerger` — слияние частичных патчей и метаданных документа персонажа;
  - `SpellQueryResolver` — фильтрация, сортировка и пагинация локального кэша заклинаний.
- `app/src/main/java/app/lss/offline/data/` — хранение и синхронизация:
  - `db/` — `AppDatabase`, `Entities`, `Daos` (схемы Room экспортируются в `app/schemas/`);
  - `prefs/` — `AppPreferences`;
  - `sync/` — `LssApiClient`, `SnapshotManager`, `SyncEngine`, `SyncWorker`, `NetworkMonitor`.
- `app/src/main/java/app/lss/offline/webview/` — перехват трафика и локальный API-мост (`OfflineWebViewClient`, `ApiBridgeController`, `LocalApiRouter`).
- `app/src/main/java/app/lss/offline/ui/` — интерфейс на Jetpack Compose (`MainActivity`, `MainViewModel`).

---

## Сборка из исходников

### Требования

- **JDK 17** (или Android Studio JBR)
- **Android SDK** (`compileSdk = 35`, `minSdk = 26`, `targetSdk = 35`)
- Файл `local.properties` в корне проекта (не отслеживается Git) с путём к SDK, например:
  ```properties
  sdk.dir=C:\\Users\\<user>\\AppData\\Local\\Android\\Sdk
  ```

### Команды

```bash
# Юнит-тесты (Debug и Release)
./gradlew testDebugUnitTest testReleaseUnitTest

# Сборка Debug APK
./gradlew assembleDebug

# Сборка Release APK (с R8 и отключённой отладкой WebView)
./gradlew assembleRelease
```

Собранный APK появится по пути:
`app/build/outputs/apk/release/LSS Offline.apk`

> [!NOTE]
> В `app/build.gradle.kts` тип сборки `release` по умолчанию использует стандартный `debug`-ключ (`signingConfigs.getByName("debug")`), чтобы при локальном пересобирании и установке поверх тестовых версий сохранялись текущая авторизация и база персонажей. Для публичного распространения или собственного канала обновлений рекомендуется подключить собственный keystore.

---

## Планы

- Сборка и адаптация оффлайн-клиента под **Windows** (в работе / запланировано).
