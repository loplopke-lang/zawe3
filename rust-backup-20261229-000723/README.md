# Sinky Project (Rust)

Гибридный чит-клиент для Minecraft Fabric **26.2**.

| Крейт | Назначение | Выход |
|-------|-----------|-------|
| `shared` | Shared memory layout | — |
| `internal` | JNI/JVMTI логика (внутри JVM) | `sinky.dll` |
| `external` | Инжект DLL + ImGui overlay | `sinky_external.exe` |

## Требования

- Windows x64
- [Rust](https://rustup.rs) (stable, MSVC toolchain)
- Visual Studio Build Tools с workload **Desktop development with C++** (нужен линкер `link.exe`)

## Сборка

```powershell
cd rust
cargo build --release
```

Результат:

```
rust\target\release\sinky.dll
rust\target\release\sinky_external.exe
```

Для удобства можно скопировать оба файла в одну папку и переименовать exe в `sinky.exe`.

## Запуск

1. Запусти Minecraft Fabric 26.2 (процесс `javaw`, не лаунчер).
2. Положи `sinky.dll` рядом с `sinky_external.exe`.
3. Запусти `sinky_external.exe`.

## Управление

| Клавиша | Действие |
|---------|----------|
| INSERT | Меню |
| END | Выход + выгрузка DLL |
| SPACE | AirJump (в игре) |

## Функции

- AirJump
- Chest ESP (по умолчанию выключен — тяжёлый JNI)
- Player ESP (белый 2D box + health bar)
- Hitbox expand (слайдер в меню)

## Структура исходников

```
rust/
├── Cargo.toml          # workspace
├── Cargo.lock
├── shared/src/lib.rs   # SinkyShared memory layout
├── internal/src/       # DLL: jvmti, mem, w2s, worker
└── external/src/       # EXE: inject, overlay, main
```
