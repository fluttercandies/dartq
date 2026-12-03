// Reads how its process was launched: the grouped run proves the read
// ran, and the suite reruns under the stock tool.
import 'package:dartq_testface_flutter/net.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test('names its script', () => expect(script(), isNotEmpty));
}
