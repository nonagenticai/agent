@proof @console
Feature: The platform's credential keys and the workspace's onboarding readiness

  @verify=F-37
  Scenario: The credential keys card names a current key per configured keyring
    Given I am signed in to the console as a platform super admin
    When I open the platform licensing page
    Then the credential keys card names a current key per configured keyring

  @verify=F-05
  Scenario: The workspace home offers the onboarding readiness check
    Given I am signed in to the console as a workspace member
    When I open the workspace home
    Then the onboarding card shows its data readiness
