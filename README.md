# LSS Offline

> [!IMPORTANT]
> **Дисклеймер**
>
> **LSS Offline** — это **неофициальный** open-source клиент сообщества для **Android** и **Windows**, предназначенный для локальной оффлайн-работы с собственными персонажами из [Long Story Short](https://longstoryshort.app/) и последующей синхронизации изменений.
>
> - Проект **не аффилирован** с командой Long Story Short и с Wizards of the Coast LLC.
> - В репозитории **нет** текстов, переводов, SRD-данных, базы заклинаний, исходников веб-приложения или логотипов/товарных знаков Long Story Short. Все веб-ассеты и данные персонажей загружаются пользователем на собственное устройство во время работы после авторизации в своём аккаунте.
> - Приложение не обходит авторизацию, серверные роли и [лимиты Long Story Short](https://longstoryshort.app/doc/main/limits/).
> - Взаимодействие с веб-интерфейсом и клиентским API (`api.longstoryshort.app`) основано на текущей веб-версии сервиса и не гарантируется официальной документацией LSS; при обновлениях сайта API или структура страниц могут измениться.
> - Права на оригинальный веб-сервис, статьи, переводы и интерфейс принадлежат [Long Story Short](https://longstoryshort.app/) (см. [Лицензию проекта](https://longstoryshort.app/doc/misc/license/)). Dungeons & Dragons и SRD — товарные знаки и материалы Wizards of the Coast LLC (SRD распространяется по лицензии CC-BY-4.0).

---

## Зачем нужно приложение

Клиент позволяет подготовить персонажей дома при подключении к интернету, полностью закрыть приложение и затем использовать листы за игровым столом без сети. После возвращения в интернет накопленные правки синхронизируются с аккаунтом LSS.

### Возможности (Android и Windows)

- **Оба вида листа персонажа** — **Интерактивный** (`/characters/digital/<id>`) и **Классический** (`/characters/builder/<id>/`), с переключением между ними на экране списка.
- **Полноценный оффлайн после одной синхронизации:**
  - статический Gatsby-бандл веб-клиента (HTML, JS, CSS, шрифты, `page-data.json`) сохраняется в локальный снапшот на устройстве;
  - персонажи, заклинания и кэш аватаров сохраняются в локальной базе SQLite (`Room` на Android / встроенный `SQLite` на Windows).
- **Очередь правок и разрешение конфликтов:**
  - локальные изменения переводят персонажа в статус `DIRTY` и при появлении сети автоматически отправляются в аккаунт;
  - при одновременном изменении персонажа на устройстве и на сервере (`CONFLICT`) доступно разрешение конфликта: **Сохранить обе (копией в LSS)**, **Перезаписать версией с устройства** или **Загрузить с сервера**.
- **Оптимизации оффлайн-режима:**
  - быстрый холодный старт без интернета, кэширование DNS (+ DoH fallback), мгновенные синтетические ответы для отсутствующих ресурсов;
  - скрытие в оффлайне некэшируемой навигации сайта (`header.nav-wrap`, `footer.footer`) и кнопка «`← Список`» в верхней панели приложения;
  - кнопка **Автономный режим** для работы строго из локального кэша;
  - печать / сохранение PDF оффлайн (`PrintManager` на Android / `window.print()` в Windows).

---

## Версия для Windows (Portable)

Версия в каталоге [windows/](windows/) написана на **Rust + нативный Win32 UI + Microsoft Edge WebView2 + встроенный SQLite**:

- **Один портативный файл `LSS Offline.exe` (~4 МБ)** — не требует установки и не содержит лишних DLL (статический CRT, статический `WebView2LoaderStatic`, встроенный C-SQLite и pure-Rust TLS через `rustls`).
- **Портативное хранение данных:** при наличии прав записи кэш, профиль WebView2 и база `lss_offline.db` создаются рядом с `.exe` в папке `LSSOfflineData` (иначе в `%LOCALAPPDATA%\LSSOffline`).
- **Минимальная нагрузка на слабые ПК:** верхняя панель нарисована нативным Win32 GDI без второго процесса браузера и без тяжелых рантаймов (.NET / Electron / JVM).
- **Системное требование:** встроенный компонент **Microsoft Edge WebView2 Runtime** (предустановлен в Windows 11 и актуальной Windows 10). Для очень старых или урезанных сборок Windows без WebView2 можно положить портативный *WebView2 Fixed Version* в папку `WebView2Fixed` рядом с `LSS Offline.exe`.

---

## Как устроено (Android)

Android-приложение построено как гибрид нативного контейнера (Kotlin + Jetpack Compose + Material 3 + `WebView` / `androidx.webkit`) и веб-интерфейса Long Story Short:

```text
WebView (longstoryshort.app)
 ├── OfflineWebViewClient + ServiceWorkerClientCompat
 │    ├── UrlRouter (классификация URL: HTML / ассеты / API / аватары / телеметрия)
 │    └── Выдача HTML, JS/CSS/шрифтов, page-data.json и аватаров из локального кэша
 └── ApiBridgeController (JS-мост для fetch / cookies / online-событий)
      └── LocalApiRouter
           ├── Онлайн: обращение к api.longstoryshort.app + обновление кэша в Room
           └── Оффлайн: чтение Room + применение патчей через SyncEngine / CharacterDocumentMerger
```

---

## Сборка из исходников

### Android

- **Требования:** JDK 17 (или Android Studio JBR), Android SDK (`compileSdk = 35`, `minSdk = 26`, `targetSdk = 35`), файл `local.properties` с `sdk.dir=...`.

```bash
# Юнит-тесты (Debug и Release)
./gradlew testDebugUnitTest testReleaseUnitTest

# Сборка Release APK (с R8 и отключённой отладкой WebView)
./gradlew assembleRelease
```

Готовый файл: `app/build/outputs/apk/release/LSS Offline.apk`

> [!NOTE]
> В `app/build.gradle.kts` тип сборки `release` по умолчанию использует стандартный `debug`-ключ (`signingConfigs.getByName("debug")`), чтобы при локальном пересобирании сохранялись авторизация и база персонажей. Для публичного канала обновлений рекомендуется подключить собственный keystore.

### Windows

- **Требования:** Rust toolchain (`x86_64-pc-windows-msvc`) и Visual Studio Build Tools (MSVC linker + Windows SDK).

```powershell
cd windows
cargo test
cargo build --release
```

Собранный исполняемый файл (`target\x86_64-pc-windows-msvc\release\lss_offline.exe`) можно переименовать в `LSS Offline.exe` и запускать из любой папки.
