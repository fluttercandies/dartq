import 'package:core/core.dart';
import 'package:feature/feature.dart';
import 'package:meta/meta.dart';

@immutable
class Screen8 {
  const Screen8(this.title);

  final String title;

  int render(Feature8 feature) {
    final value = feature.run(8);
    if (value < 0) {
      return -value;
    }
    return value + Model8(value).compute(1);
  }
}

String title8() => makeFeature8(8).label();
