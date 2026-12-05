import 'package:core/core.dart';
import 'package:feature/feature.dart';
import 'package:meta/meta.dart';

@immutable
class Screen7 {
  const Screen7(this.title);

  final String title;

  int render(Feature7 feature) {
    final value = feature.run(7);
    if (value < 0) {
      return -value;
    }
    return value + Model7(value).compute(1);
  }
}

String title7() => makeFeature7(7).label();
