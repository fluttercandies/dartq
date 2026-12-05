import 'package:core/core.dart';

/// Feature 2, built on [Model2].
class Feature2 {
  Feature2(this.model);

  final Model2 model;

  int run(int input) {
    final base = helper2(model.value, input);
    return base + model.compute(input);
  }

  String label() => describe2(model);
}

Feature2 makeFeature2(int v) => Feature2(Model2(v));
