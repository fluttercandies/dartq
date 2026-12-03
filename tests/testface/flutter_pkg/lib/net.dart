// Library code of the Flutter test-face parity fixture with drifting reads
// in its closure: dartq keys the suites reaching it and caches an outcome
// only once the grouped tester proved the enclosing functions never ran.
import 'dart:io';

/// Never called by any suite: its socket read stays uncompiled.
Future<void> connect() async {
  await Socket.connect('localhost', 9);
}

/// Called by `launch_test.dart`: a read of how the process was launched.
String script() => Platform.script.toString();

int add(int a, int b) => a + b;
