// The program `dartq ide enable` points the IDEs at: VS Code through
// `dart.analyzerPath` (run as `dart <this> --lsp ...`), JetBrains through
// `-Ddart.server.vm.options=<this>` (run as `dart <this> language-server
// --protocol=analyzer ...`). It lives at ~/.dartq/ide/trampoline.dart, or in
// a repository (`dartq ide enable --project`), so it names no path of its
// own: the dartq it runs is the one ~/.dartq/ide/dartq records, else the
// first `dartq` on PATH, else a usual install location.
//
// The IDE always gets a language server: when no dartq is found or it does
// not pass its probe (`ide proxy --check --contract 1`, 3 s; a dartq that
// does not know contract 1 fails it), this runs the stock one. Either way
// this process becomes the server by execv(2): the pid the IDE manages,
// its stdio and its exit code are the server's, and no Dart VM stays
// resident. Only when execv itself fails does this start the stock server
// as a child and wait for it.
import 'dart:convert';
import 'dart:ffi';
import 'dart:io';

/// What this file expects of `dartq ide proxy`: `--dart <vm> -- <the IDE's
/// arguments>`, stdio inherited, the server's exit code.
const contract = '1';

typedef _ExecvC = Int32 Function(Pointer<Uint8>, Pointer<Pointer<Uint8>>);
typedef _Execv = int Function(Pointer<Uint8>, Pointer<Pointer<Uint8>>);
typedef _MallocC = Pointer<Void> Function(IntPtr);
typedef _Malloc = Pointer<Void> Function(int);

/// Replaces this process with [path] run as `[path, ...args]`; returns only
/// when execv fails.
void execv(String path, List<String> args) {
  try {
    final libc = DynamicLibrary.process();
    final malloc = libc.lookupFunction<_MallocC, _Malloc>('malloc');
    Pointer<Uint8> native(String text) {
      final bytes = utf8.encode(text);
      final pointer = malloc(bytes.length + 1).cast<Uint8>();
      pointer.asTypedList(bytes.length).setAll(0, bytes);
      pointer[bytes.length] = 0;
      return pointer;
    }

    final argv = [path, ...args];
    final array = malloc(
      (argv.length + 1) * sizeOf<Pointer<Uint8>>(),
    ).cast<Pointer<Uint8>>();
    for (var at = 0; at < argv.length; at++) {
      array[at] = native(argv[at]);
    }
    array[argv.length] = nullptr;
    libc.lookupFunction<_ExecvC, _Execv>('execv')(native(path), array);
  } on Object {
    // No execv here: the caller falls back.
  }
}

/// The dartq to run: the one `dartq ide enable` recorded, else `PATH`'s,
/// else a usual install location — the first that is a file.
String? findDartq() {
  try {
    final env = Platform.environment;
    final home = env['HOME'] ?? '';
    final candidates = <String>[];
    try {
      candidates.add(File('$home/.dartq/ide/dartq').readAsStringSync().trim());
    } on Object {
      // Not recorded.
    }
    for (final dir in (env['PATH'] ?? '').split(':')) {
      if (dir.startsWith('/')) candidates.add('$dir/dartq');
    }
    candidates.addAll([
      '/opt/homebrew/bin/dartq',
      '/usr/local/bin/dartq',
      '$home/.cargo/bin/dartq',
    ]);
    for (final path in candidates) {
      if (path.startsWith('/') && File(path).existsSync()) return path;
    }
  } on Object {
    // No dartq.
  }
  return null;
}

/// Whether [dartq] runs the proxy under [contract]: its probe exits 0 at
/// once.
Future<bool> proxyRuns(String dartq) async {
  try {
    final probe = await Process.start(dartq, [
      'ide',
      'proxy',
      '--check',
      '--contract',
      contract,
    ]);
    probe.stdin.close().ignore();
    probe.stdout.drain<void>().ignore();
    probe.stderr.drain<void>().ignore();
    final code = await probe.exitCode.timeout(
      const Duration(seconds: 3),
      onTimeout: () {
        probe.kill(ProcessSignal.sigkill);
        return -1;
      },
    );
    return code == 0;
  } on Object {
    return false;
  }
}

/// `dart language-server`'s arguments from the IDE's: JetBrains passes
/// them whole, VS Code passes `--lsp ...` and leaves the command out.
List<String> stockArgs(List<String> args) {
  if (args.isNotEmpty && args.first == 'language-server') return args;
  return [
    'language-server',
    ...args.where((arg) => arg != '--lsp'),
    if (!args.any(
      (arg) => arg == '--protocol' || arg.startsWith('--protocol='),
    ))
      '--protocol=lsp',
  ];
}

Future<void> main(List<String> args) async {
  final dart = Platform.resolvedExecutable;
  final dartq = findDartq();
  if (dartq != null && await proxyRuns(dartq)) {
    execv(dartq, [
      'ide',
      'proxy',
      '--contract',
      contract,
      '--dart',
      dart,
      '--',
      ...args,
    ]);
  }
  execv(dart, stockArgs(args));
  final child = await Process.start(
    dart,
    stockArgs(args),
    mode: ProcessStartMode.inheritStdio,
  );
  for (final signal in [ProcessSignal.sigterm, ProcessSignal.sigint]) {
    signal.watch().listen((_) => child.kill(signal));
  }
  exit(await child.exitCode);
}
