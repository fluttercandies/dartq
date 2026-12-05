import 'package:core/core.dart';
import 'package:feature/feature.dart';
import 'package:meta/meta.dart';

@immutable
class Screen6 {
  const Screen6(this.title);

  final String title;

  int render(Feature6 feature) {
    final value = feature.run(6);
    if (value < 0) {
      return -value;
    }
    return value + Model6(value).compute(1);
  }
}

String title6() => makeFeature6(6).label();
