// Reads the wall clock in a file reached through a symlinked directory:
// no run ever replays it.
import 'package:flutter_test/flutter_test.dart';

import 'support/clock_read.dart';

void main() {
  test('reads the clock through a symlink', () => expect(year(), greaterThan(2000)));
}
