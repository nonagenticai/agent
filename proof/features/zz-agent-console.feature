@proof @console
Feature: The case verdicts table stacks on a phone

  @verify=AC-1
  Scenario: The case verdicts table stacks at phone width
    Given I am signed in to the console as the tenant admin
    And I open a case with gate verdicts
    When I set the viewport to 390 by 844
    Then the verdicts table does not scroll sideways
    And each verdict cell shows its label

  # C1-1: the journey used to claim "Nothing blocks a release" from its own
  # per-activity count while the operations matrix and the cut gate listed missing
  # required routes. It now quotes the platform's release-readiness verdict.
  @verify=RV-C11
  Scenario: The journey quotes the release gate instead of its own count
    Given I open the job journey
    Then the journey shows the platform's release verdict
    And the journey no longer claims release readiness from the activity meter

  # D-1: Watch used to switch the detail pane in below the fold (measured y=1325 at
  # 1440 px, y=2208 at 756, y=3376 at 390) without scrolling: the click looked inert.
  @verify=RV-D1
  Scenario: Watch brings the conversation detail into view
    Given I open the live console
    And the console shows a conversation that needs me
    When I set the viewport to 390 by 844
    And I watch the first conversation that needs me
    Then the conversation detail is in the viewport

  # C3-2: "N more in the list" replaced the page's whole status filter and the
  # label stayed stale. It now expands that lane in place.
  @verify=RV-C32
  Scenario: A lane's "more" expands it in place
    Given I open the job's cases page
    When I expand the first lane that has more cases
    Then the lane shows more cases and the status filter is unchanged

  # B3-4 (register, 2026-12-01): a store document showed only its source beside
  # Delete — its passages were not readable at all (strata had no document read
  # route). It now has one, and the console shows the passages beside Delete.
  @verify=RV-B34
  Scenario: A store document shows its source and its passages
    Given I open the job's knowledge stores
    When I open the first store document
    Then the document shows its passages beside Delete
