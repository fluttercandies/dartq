import 'package:core/core.dart';
import 'package:feature/feature.dart';
import 'package:meta/meta.dart';

@immutable
class Screen9 {
  const Screen9(this.title);

  final String title;

  int render(Feature9 feature) {
    final value = feature.run(9);
    if (value < 0) {
      return -value;
    }
    return value + Model9(value).compute(1);
  }
}

String title9() => makeFeature9(9).label();
