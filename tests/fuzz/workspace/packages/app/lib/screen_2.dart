import 'package:core/core.dart';
import 'package:feature/feature.dart';
import 'package:meta/meta.dart';

@immutable
class Screen2 {
  const Screen2(this.title);

  final String title;

  int render(Feature2 feature) {
    final value = feature.run(2);
    if (value < 0) {
      return -value;
    }
    return value + Model2(value).compute(1);
  }
}

String title2() => makeFeature2(2).label();
