// Reaches a clock read only after `pick` was optimized: no run ever
// replays it.
import 'package:flutter_test/flutter_test.dart';

import 'inline_clock.dart';

void main() {
  test('reads the clock from an optimized caller', () async {
    var sum = 0;
    for (var i = 0; i < 300000; i++) {
      sum += pick(i, false);
    }
    await Future<void>.delayed(const Duration(milliseconds: 300));
    expect(sum, greaterThan(0));
    expect(pick(0, true), inInclusiveRange(0, 999));
  });
}
