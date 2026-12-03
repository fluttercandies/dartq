// Reads the wall clock: the grouped run proves the read ran, so no run
// ever replays it.
import 'package:flutter_test/flutter_test.dart';

void main() {
  test('reads the clock', () => expect(DateTime.now().year, greaterThan(2000)));
}
