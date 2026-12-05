import 'package:core/core.dart';

/// Feature 8, built on [Model8].
class Feature8 {
  Feature8(this.model);

  final Model8 model;

  int run(int input) {
    final base = helper8(model.value, input);
    return base + model.compute(input);
  }

  String label() => describe8(model);
}

Feature8 makeFeature8(int v) => Feature8(Model8(v));
